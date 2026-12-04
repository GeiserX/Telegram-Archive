"""Video thumbnail source order: Telegram's thumb first, local still second."""

import asyncio
import io
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import pytest
from PIL import Image
from telethon import TelegramClient
from telethon.sessions import MemorySession
from telethon.tl import types

from telegram_archive.telegram_backup import (
    _cache_telegram_video_thumb,
    _pre_generate_thumbnail,
    _telegram_video_thumb,
)


def _jpeg_bytes(width: int = 320, height: int = 180, *, mode: str = "RGB") -> bytes:
    buffer = io.BytesIO()
    Image.new(mode, (width, height), "red").save(buffer, "JPEG")
    return buffer.getvalue()


def _photo_size(width: int, height: int) -> types.PhotoSize:
    return types.PhotoSize("x", width, height, 1000)


def test_a_picks_the_largest_usable_server_thumb() -> None:
    """Stripped sizes are placeholders; 90px is too soft for a chat bubble."""
    document = SimpleNamespace(
        thumbs=[
            types.PhotoStrippedSize("s", b"not-a-real-thumb"),
            _photo_size(90, 90),
            _photo_size(320, 180),
            _photo_size(240, 240),
        ]
    )
    assert _telegram_video_thumb(document) is not None
    assert _telegram_video_thumb(document).w == 320


def test_a_is_unavailable_when_only_small_or_stripped_thumbs_exist() -> None:
    document = SimpleNamespace(thumbs=[types.PhotoStrippedSize("s", b"not-a-real-thumb"), _photo_size(90, 90)])
    assert _telegram_video_thumb(document) is None


class _FakeClient:
    def __init__(self, data: bytes | None) -> None:
        self.data = data
        self.calls = 0

    async def download_media(self, message, file=None, thumb=None):
        self.calls += 1
        return self.data


def _fake_client(data: bytes | None) -> _FakeClient:
    return _FakeClient(data)


def _video_message() -> SimpleNamespace:
    return SimpleNamespace(media=SimpleNamespace(document=SimpleNamespace(thumbs=[_photo_size(320, 180)])))


@pytest.mark.parametrize("mode", ["RGB", "L"])
def test_a_writes_the_server_thumb_at_320(tmp_path: Path, mode: str) -> None:
    media_root = tmp_path / "media"
    source = media_root / "chat1" / "video.mp4"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"video")

    async def run() -> bool:
        return await _cache_telegram_video_thumb(
            _fake_client(_jpeg_bytes(640, 360, mode=mode)), _video_message(), str(source), str(media_root), "video"
        )

    assert asyncio.run(run()) is True
    thumb320 = media_root / ".thumbs" / "320" / "chat1" / "video.mp4.webp"
    assert thumb320.exists()
    with Image.open(thumb320) as image:
        assert (image.format, image.mode, image.size) == ("WEBP", "RGB", (320, 180))


def test_a_downloads_a_progressive_document_thumb(tmp_path: Path) -> None:
    source = tmp_path / "chat1" / "video.mp4"
    thumb = types.PhotoSizeProgressive("x", 320, 180, [800, 1400])
    document = types.Document(1, 2, b"fixture", datetime(2026, 1, 1), "video/mp4", 10000, 3, [], thumbs=[thumb])
    message = types.Message(id=1, peer_id=types.PeerUser(1), media=types.MessageMediaDocument(document=document))

    async def run() -> None:
        client = TelegramClient(MemorySession(), 1, "fixture")
        with patch.object(client, "_download_file", new=AsyncMock(return_value=_jpeg_bytes())) as download:
            assert await _cache_telegram_video_thumb(client, message, str(source), str(tmp_path), "video")
        location = download.await_args.args[0]
        assert (location.id, location.thumb_size) == (document.id, thumb.type)
        assert download.await_args.kwargs["file_size"] == 1400
        assert download.await_args.kwargs["dc_id"] == document.dc_id

    asyncio.run(run())


def test_a_failure_leaves_the_cache_for_b(tmp_path: Path) -> None:
    media_root = tmp_path / "media"
    source = media_root / "chat1" / "video.mp4"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"video")

    async def run() -> bool:
        return await _cache_telegram_video_thumb(
            _fake_client(None), _video_message(), str(source), str(media_root), "video"
        )

    assert asyncio.run(run()) is False
    assert not (media_root / ".thumbs" / "320" / "chat1" / "video.mp4.webp").exists()


async def test_failed_webp_write_leaves_no_partial_thumbnail(tmp_path: Path) -> None:
    source = tmp_path / "chat1" / "video.mp4"
    source.parent.mkdir()
    source.write_bytes(b"video")
    client = _fake_client(_jpeg_bytes())

    def fail_save(_image, path, *_args, **_kwargs):
        Path(path).write_bytes(b"partial WebP")
        raise OSError("thumbnail write failed")

    with patch.object(Image.Image, "save", autospec=True, side_effect=fail_save) as save:
        assert await _cache_telegram_video_thumb(client, _video_message(), str(source), str(tmp_path), "video") is False

    save.assert_called_once()
    assert list((tmp_path / ".thumbs" / "320" / "chat1").iterdir()) == []
    assert source.read_bytes() == b"video"


async def test_cancelled_thumbnail_fetch_propagates_without_leaving_a_partial_file(tmp_path: Path) -> None:
    source = tmp_path / "chat1" / "video.mp4"
    source.parent.mkdir()
    source.write_bytes(b"video")
    client = SimpleNamespace(download_media=AsyncMock(side_effect=asyncio.CancelledError))
    message = _video_message()

    with pytest.raises(asyncio.CancelledError):
        await _cache_telegram_video_thumb(client, message, str(source), str(tmp_path), "video")

    client.download_media.assert_awaited_once_with(message, file=bytes, thumb=message.media.document.thumbs[0])
    assert not (tmp_path / ".thumbs").exists()
    assert source.read_bytes() == b"video"


@pytest.mark.parametrize("relative_path", ["media/video.mp4", "outside/video.mp4"])
async def test_thumbnail_cache_requires_a_folder_under_the_media_root(tmp_path: Path, relative_path: str) -> None:
    media_root = tmp_path / "media"
    source = tmp_path / relative_path
    client = _fake_client(_jpeg_bytes())

    assert await _cache_telegram_video_thumb(client, _video_message(), str(source), str(media_root), "video") is False
    assert client.calls == 0
    assert not (media_root / ".thumbs").exists()


async def test_a_cached_server_thumb_is_reused_without_downloading(tmp_path: Path) -> None:
    source = tmp_path / "chat1" / "video.mp4"
    cached = tmp_path / ".thumbs" / "320" / "chat1" / "video.mp4.webp"
    cached.parent.mkdir(parents=True)
    Image.new("RGB", (320, 180), "green").save(cached)
    original = cached.read_bytes()
    client = _fake_client(_jpeg_bytes())

    assert await _cache_telegram_video_thumb(client, _video_message(), str(source), str(tmp_path), "video") is True
    assert client.calls == 0
    assert cached.read_bytes() == original


def test_b_generates_the_local_320px_still(tmp_path: Path) -> None:
    media_root = tmp_path / "media"
    source = media_root / "chat1" / "video.mp4"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"video")
    calls = []

    def fake_generate(source_path, dest, size):
        calls.append(size)
        dest.parent.mkdir(parents=True, exist_ok=True)
        with Image.new("RGB", (320, 180), "blue") as image:
            image.save(dest, "WEBP")
        return True

    with patch("telegram_archive.web.thumbnails._generate_video_sync", fake_generate):
        _pre_generate_thumbnail(str(source), str(media_root))

    assert calls == [320]
    thumb320 = media_root / ".thumbs" / "320" / "chat1" / "video.mp4.webp"
    assert thumb320.exists()
    with Image.open(thumb320) as image:
        assert image.width <= 320 and image.height <= 320


def test_b_does_not_run_ffmpeg_when_a_320px_still_is_already_cached(tmp_path: Path) -> None:
    media_root = tmp_path / "media"
    source = media_root / "chat1" / "video.mp4"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"video")
    thumb320 = media_root / ".thumbs" / "320" / "chat1" / "video.mp4.webp"
    thumb320.parent.mkdir(parents=True)
    Image.new("RGB", (320, 180), "green").save(thumb320, "WEBP")

    with patch("telegram_archive.web.thumbnails._generate_video_sync") as generate:
        _pre_generate_thumbnail(str(source), str(media_root))

    generate.assert_not_called()
