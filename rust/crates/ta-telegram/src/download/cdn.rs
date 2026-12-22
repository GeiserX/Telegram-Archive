//! Redirects grant only a file token to the CDN. Hashes, reuploads and
//! routing information always come from regular, authorized data centers.
use super::{Backup, CHUNK, Download, Error, MIB, Options, Result, Staging, tl};
use crate::retry::Call;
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

/// How a redirected download ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fetched {
    Complete(u64),
    /// Telegram revoked the file or request token. Every staged byte below
    /// this offset came from the origin or matched an origin hash.
    Origin(u64),
}

// Telegram tells clients to continue with origin GetFile for these.
// Hash mismatches and other failures stay fatal.
fn token_rejected(error: &Error) -> bool {
    matches!(error, Error::Rpc { name, .. }
        if name == "FILE_TOKEN_INVALID" || name == "REQUEST_TOKEN_INVALID")
}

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
    ) -> Result<Fetched> {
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
    ) -> Result<Fetched> {
        let mut hashes = Hashes(BTreeMap::new());
        hashes.add(std::mem::take(&mut redirect.file_hashes), source.bound())?;
        let direct = offset;
        let mut verified = offset;
        let mut pending = Vec::new();
        loop {
            let Some(mut data) = self
                .cdn_page(
                    origin,
                    cdn,
                    &redirect.file_token,
                    offset,
                    &mut hashes,
                    source.bound(),
                )
                .await?
            else {
                return Ok(Fetched::Origin(verified));
            };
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
                    let Some(more) = self
                        .hashes_at(origin, &redirect.file_token, verified)
                        .await?
                    else {
                        return Ok(Fetched::Origin(verified));
                    };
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
                    let Some(tail) = self
                        .hashes_at(origin, &redirect.file_token, verified)
                        .await?
                    else {
                        return Ok(Fetched::Origin(verified));
                    };
                    if !tail.is_empty() || !hashes.0.is_empty() {
                        return Err(Error::Cdn);
                    }
                }
                return Ok(Fetched::Complete(verified));
            }
        }
    }

    async fn hashes_at(
        &self,
        origin: i32,
        token: &[u8],
        offset: u64,
    ) -> Result<Option<Vec<FileHash>>> {
        let request = GetCdnFileHashes {
            file_token: token.to_vec(),
            offset: offset as i64,
        };
        match self.media_read(origin, &request).await {
            Err(e) if token_rejected(&e) => Ok(None),
            result => result.map(Some),
        }
    }

    /// None means Telegram revoked the token and the origin must continue.
    async fn cdn_page(
        &self,
        origin: i32,
        cdn: &mut impl Reader,
        token: &[u8],
        offset: u64,
        hashes: &mut Hashes,
        bound: u64,
    ) -> Result<Option<Vec<u8>>> {
        let mut attempts = self.retry.attempts(Call::Named("download_media"));
        let mut reuploaded = false;
        loop {
            let read = cdn.get(GetCdnFile {
                file_token: token.to_vec(),
                offset: offset as i64,
                limit: CHUNK,
            });
            let reply = timeout(Duration::from_secs(60), read).await;
            let lost = matches!(reply, Ok(Err(Error::Disconnected)));
            if matches!(reply, Ok(Ok(_))) {
                attempts.answered();
            }
            match reply.unwrap_or(Err(Error::Disconnected)) {
                Ok(CdnFile::File(page)) => return Ok(Some(page.bytes)),
                Ok(CdnFile::ReuploadNeeded(need)) => {
                    if reuploaded || need.request_token.is_empty() {
                        return Err(Error::Cdn);
                    }
                    reuploaded = true;
                    let reupload = ReuploadCdnFile {
                        file_token: token.to_vec(),
                        request_token: need.request_token,
                    };
                    match self.media_read(origin, &reupload).await {
                        Err(e) if token_rejected(&e) => return Ok(None),
                        more => hashes.add(more?, bound)?,
                    }
                }
                Err(e) if token_rejected(&e) => return Ok(None),
                Err(e) => attempts.wait(e, lost).await?,
            }
        }
    }
}
