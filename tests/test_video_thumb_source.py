"""Video thumbnail source order: Telegram's thumb first, local still second."""

import asyncio
import io
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from PIL import Image
from telethon import TelegramClient
from telethon.sessions import MemorySession
from telethon.tl import types

from telegram_archive.telegram_backup import (
    _cache_telegram_video_thumb,
    _pre_generate_thumbnail,
    _telegram_video_thumb,
)


def _jpeg_bytes(width: int = 320, height: int = 180) -> bytes:
    buffer = io.BytesIO()
    Image.new("RGB", (width, height), "red").save(buffer, "JPEG")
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


def test_a_writes_the_server_thumb_at_320(tmp_path: Path) -> None:
    media_root = tmp_path / "media"
    source = media_root / "chat1" / "video.mp4"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"video")

    async def run() -> bool:
        return await _cache_telegram_video_thumb(
            _fake_client(_jpeg_bytes()), _video_message(), str(source), str(media_root), "video"
        )

    assert asyncio.run(run()) is True
    thumb320 = media_root / ".thumbs" / "320" / "chat1" / "video.mp4.webp"
    assert thumb320.exists()
    with Image.open(thumb320) as image:
        assert image.width <= 320 and image.height <= 320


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
