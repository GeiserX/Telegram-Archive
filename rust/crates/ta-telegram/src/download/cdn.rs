//! Redirects grant only a file token to the CDN. Hashes, reuploads and
//! routing information always come from regular, authorized data centers.
use super::{Backup, CHUNK, Download, Error, MIB, Options, Result, Staging, tl};
use ctr::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};
use tl::{
    enums::{FileHash, upload::CdnFile},
    functions::upload::{GetCdnFile, GetCdnFileHashes, ReuploadCdnFile},
    types::upload::FileCdnRedirect,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    time::timeout,
};

mod connection;
#[cfg(test)]
mod tests;

trait Reader {
    async fn get(&mut self, request: GetCdnFile) -> Result<CdnFile>;
}

struct Hashes(BTreeMap<u64, (usize, [u8; 32])>);

impl Hashes {
    fn covering(&self, position: u64) -> Option<u64> {
        let (&start, &(length, _)) = self.0.range(..=position).next_back()?;
        (position - start < length as u64).then_some(start)
    }

    fn add(&mut self, hashes: Vec<FileHash>, bound: u64) -> Result<()> {
        for FileHash::Hash(h) in hashes {
            let offset = u64::try_from(h.offset).map_err(|_| Error::Cdn)?;
            if !(1..=MIB as i32).contains(&h.limit) || offset + h.limit as u64 > bound {
                return Err(Error::Cdn);
            }
            let entry = (h.limit as usize, h.hash.try_into().map_err(|_| Error::Cdn)?);
            if self
                .0
                .range(..offset)
                .next_back()
                .is_some_and(|(&a, &(n, _))| a + n as u64 > offset)
                || self
                    .0
                    .range(offset + 1..offset + h.limit as u64)
                    .next()
                    .is_some()
                || self.0.insert(offset, entry).is_some_and(|old| old != entry)
                || self.0.len() > 4096
            {
                return Err(Error::Cdn);
            }
        }
        Ok(())
    }
}

// Telegram replaces the low 32 bits of the IV with the absolute AES
// block index in network order, including on retries and late redirects.
fn decrypt(redirect: &FileCdnRedirect, offset: u64, data: &mut [u8]) -> Result<()> {
    let mut iv: [u8; 16] = redirect
        .encryption_iv
        .as_slice()
        .try_into()
        .map_err(|_| Error::Cdn)?;
    let counter = u32::try_from(offset / 16).map_err(|_| Error::Cdn)?;
    iv[12..].copy_from_slice(&counter.to_be_bytes());
    let mut cipher = ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&redirect.encryption_key, &iv)
        .map_err(|_| Error::Cdn)?;
    cipher.try_apply_keystream(data).map_err(|_| Error::Cdn)
}

impl Backup<'_> {
    pub(super) async fn redirect(
        &self,
        origin: i32,
        redirect: FileCdnRedirect,
        options: &Options,
        source: &Download,
        file: &mut Staging,
        offset: u64,
    ) -> Result<u64> {
        if redirect.dc_id <= 0
            || redirect.dc_id == origin
            || redirect.dc_id == self.session.home_dc_id().map_err(|_| Error::Store)?
            || redirect.file_token.is_empty()
            || redirect.encryption_key.len() != 32
            || redirect.encryption_iv.len() != 16
        {
            return Err(Error::Cdn);
        }
        let mut connection = connection::Connection::new(self, redirect.dc_id, options).await?;
        self.verified(origin, redirect, &mut connection, source, file, offset)
            .await
    }

    async fn verified(
        &self,
        origin: i32,
        mut redirect: FileCdnRedirect,
        cdn: &mut impl Reader,
        source: &Download,
        file: &mut Staging,
        mut offset: u64,
    ) -> Result<u64> {
        let mut hashes = Hashes(BTreeMap::new());
        hashes.add(std::mem::take(&mut redirect.file_hashes), source.bound())?;
        let direct = offset;
        let mut verified = offset;
        let mut pending = Vec::new();
        loop {
            let mut data = self
                .cdn_page(
                    origin,
                    cdn,
                    &redirect.file_token,
                    offset,
                    &mut hashes,
                    source.bound(),
                )
                .await?;
            let len = data.len();
            if len > CHUNK as usize || offset + len as u64 > source.bound() {
                return Err(Error::Size);
            }
            decrypt(&redirect, offset, &mut data)?;
            offset += len as u64;
            pending.extend_from_slice(&data);
            // A trusted range may span several CDN pages or share a page
            // with other ranges. Retain only the incomplete trailing range.
            let mut used = 0;
            while used < pending.len() {
                if hashes.covering(verified).is_none() {
                    let more = self
                        .media_read(
                            origin,
                            &GetCdnFileHashes {
                                file_token: redirect.file_token.clone(),
                                offset: verified as i64,
                            },
                        )
                        .await?;
                    hashes.add(more, source.bound())?;
                }
                let start = hashes.covering(verified).ok_or(Error::Cdn)?;
                if start < verified {
                    // A late redirect can split a hash range. Include the
                    // already staged origin prefix in the same digest.
                    if verified != direct || used != 0 {
                        return Err(Error::Cdn);
                    }
                    file.seek(SeekFrom::Start(start)).await?;
                    let mut prefix = vec![0; (verified - start) as usize];
                    file.read_exact(&mut prefix).await?;
                    file.seek(SeekFrom::Start(start)).await?;
                    prefix.append(&mut pending);
                    pending = prefix;
                    verified = start;
                }
                let &(size, digest) = hashes.0.get(&verified).ok_or(Error::Cdn)?;
                let Some(range) = pending.get(used..used + size) else {
                    break;
                };
                if Sha256::digest(range)[..] != digest {
                    return Err(Error::Cdn);
                }
                file.write_all(range).await?;
                used += size;
                verified += size as u64;
            }
            // An empty first page after a late redirect skips the loop above.
            // A range starting in the staged prefix may still prove more bytes exist.
            hashes
                .0
                .retain(|&start, (size, _)| start + *size as u64 > verified);
            pending.drain(..used);
            if len < CHUNK as usize || Some(offset) == source.expected_bytes {
                if verified != offset || source.expected_bytes.is_some_and(|size| size != verified)
                {
                    return Err(Error::Size);
                }
                // An untrusted CDN cannot establish EOF by returning a
                // short page at a valid hash boundary.
                if source.expected_bytes.is_none() {
                    let tail = self
                        .media_read(
                            origin,
                            &GetCdnFileHashes {
                                file_token: redirect.file_token.clone(),
                                offset: verified as i64,
                            },
                        )
                        .await?;
                    if !tail.is_empty() || !hashes.0.is_empty() {
                        return Err(Error::Cdn);
                    }
                }
                return Ok(verified);
            }
        }
    }

    async fn cdn_page(
        &self,
        origin: i32,
        cdn: &mut impl Reader,
        token: &[u8],
        offset: u64,
        hashes: &mut Hashes,
        bound: u64,
    ) -> Result<Vec<u8>> {
        let mut failures = 0;
        let mut reuploaded = false;
        loop {
            let read = cdn.get(GetCdnFile {
                file_token: token.to_vec(),
                offset: offset as i64,
                limit: CHUNK,
            });
            match timeout(Duration::from_secs(60), read)
                .await
                .unwrap_or(Err(Error::Disconnected))
            {
                Ok(CdnFile::File(page)) => return Ok(page.bytes),
                Ok(CdnFile::ReuploadNeeded(need)) => {
                    if reuploaded || need.request_token.is_empty() {
                        return Err(Error::Cdn);
                    }
                    reuploaded = true;
                    let more = self
                        .media_read(
                            origin,
                            &ReuploadCdnFile {
                                file_token: token.to_vec(),
                                request_token: need.request_token,
                            },
                        )
                        .await?;
                    hashes.add(more, bound)?;
                }
                Err(e) => {
                    self.retry.wait(failures, e).await?;
                    failures += 1;
                }
            }
        }
    }
}
