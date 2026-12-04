"""Tests for thumbnail generation (telegram_archive/web/thumbnails.py)."""

import asyncio
import shutil
import struct
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

from telegram_archive.web.thumbnails import (
    _IMAGE_EXTENSIONS,
    _MAX_SOURCE_BYTES,
    ALLOWED_SIZES,
    WEBP_QUALITY,
    _check_ffmpeg,
    _generate_sync,
    _generate_video_sync,
    _is_image,
    _is_video,
    _thumb_path,
    ensure_thumbnail,
)


def _moov_last_clip(path: Path, pad: int) -> None:
    """Write a real H.264 clip laid out ftyp, mdat, moov, its mdat grown by
    ``pad`` bytes of hole after the samples. The samples keep their offsets, so
    the clip still plays, and the file is ``pad`` bytes larger without using
    the disk."""
    small = path.with_suffix(".small.mp4")
    build = subprocess.run(
        ["ffmpeg", "-y", "-f", "lavfi", "-i", "testsrc=duration=2:size=64x64:rate=10", str(small)],
        capture_output=True,
        timeout=30,
    )
    assert build.returncode == 0, build.stderr.decode()[-300:]
    data = small.read_bytes()
    boxes, at = [], 0
    while at < len(data):
        size, kind = struct.unpack(">I4s", data[at : at + 8])
        boxes.append((kind, data[at : at + size]))
        at += size
    assert [k for k, _ in boxes][-2:] == [b"mdat", b"moov"], [k for k, _ in boxes]
    with path.open("wb") as out:
        for kind, box in boxes:
            if kind == b"mdat":
                out.write(struct.pack(">I4s", len(box) + pad, b"mdat") + box[8:])
                out.seek(pad, 1)
            else:
                out.write(box)


class TestIsImage(unittest.TestCase):
    """Test _is_image file extension detection."""

    def test_recognizes_jpg(self):
        """_is_image returns True for .jpg files."""
        self.assertTrue(_is_image("photo.jpg"))

    def test_recognizes_jpeg(self):
        """_is_image returns True for .jpeg files."""
        self.assertTrue(_is_image("photo.jpeg"))

    def test_recognizes_png(self):
        """_is_image returns True for .png files."""
        self.assertTrue(_is_image("image.png"))

    def test_recognizes_gif(self):
        """_is_image returns True for .gif files."""
        self.assertTrue(_is_image("anim.gif"))

    def test_recognizes_webp(self):
        """_is_image returns True for .webp files."""
        self.assertTrue(_is_image("thumb.webp"))

    def test_recognizes_bmp(self):
        """_is_image returns True for .bmp files."""
        self.assertTrue(_is_image("old.bmp"))

    def test_recognizes_tiff(self):
        """_is_image returns True for .tiff files."""
        self.assertTrue(_is_image("scan.tiff"))

    def test_rejects_mp4(self):
        """_is_image returns False for video files."""
        self.assertFalse(_is_image("video.mp4"))

    def test_rejects_txt(self):
        """_is_image returns False for text files."""
        self.assertFalse(_is_image("readme.txt"))

    def test_rejects_pdf(self):
        """_is_image returns False for pdf files."""
        self.assertFalse(_is_image("doc.pdf"))

    def test_case_insensitive(self):
        """_is_image is case-insensitive for extensions."""
        self.assertTrue(_is_image("PHOTO.JPG"))
        self.assertTrue(_is_image("Image.PNG"))

    def test_no_extension_returns_false(self):
        """_is_image returns False for files without extension."""
        self.assertFalse(_is_image("noext"))


class TestIsVideo(unittest.TestCase):
    """Test _is_video file extension detection."""

    def test_recognizes_mp4(self):
        self.assertTrue(_is_video("clip.mp4"))

    def test_recognizes_mkv(self):
        self.assertTrue(_is_video("movie.mkv"))

    def test_recognizes_webm(self):
        self.assertTrue(_is_video("anim.webm"))

    def test_recognizes_mov(self):
        self.assertTrue(_is_video("video.mov"))

    def test_rejects_jpg(self):
        self.assertFalse(_is_video("photo.jpg"))

    def test_rejects_txt(self):
        self.assertFalse(_is_video("readme.txt"))

    def test_case_insensitive(self):
        self.assertTrue(_is_video("CLIP.MP4"))
        self.assertTrue(_is_video("Video.MKV"))

    def test_no_extension_returns_false(self):
        self.assertFalse(_is_video("noext"))


class TestCheckFfmpeg(unittest.TestCase):
    """Test _check_ffmpeg detection."""

    @patch("telegram_archive.web.thumbnails.shutil.which", return_value="/usr/bin/ffmpeg")
    def test_returns_true_when_available(self, _mock):
        import telegram_archive.web.thumbnails as mod

        mod._FFMPEG_AVAILABLE = None
        self.assertTrue(_check_ffmpeg())

    @patch("telegram_archive.web.thumbnails.shutil.which", return_value=None)
    def test_returns_false_when_missing(self, _mock):
        import telegram_archive.web.thumbnails as mod

        mod._FFMPEG_AVAILABLE = None
        self.assertFalse(_check_ffmpeg())


class TestGenerateVideoSync(unittest.TestCase):
    """Test _generate_video_sync."""

    @unittest.skipUnless(shutil.which("ffmpeg"), "ffmpeg not installed")
    def test_large_clip_with_index_at_end_gets_a_still(self):
        """A 300 MB clip whose index (moov) sits after its data, as Telegram
        delivers them, still gets a thumbnail. A byte gate at 200 MB answered
        404 for these, so the chat drew no still for any large video (#578)."""
        with tempfile.TemporaryDirectory() as tmpdir:
            source = Path(tmpdir) / "clip.mp4"
            _moov_last_clip(source, pad=300 * 1024 * 1024)
            self.assertGreater(source.stat().st_size, 300 * 1024 * 1024)
            dest = Path(tmpdir) / "out.webp"
            self.assertTrue(_generate_video_sync(source, dest, 320))
            self.assertTrue(dest.exists())

    @patch("telegram_archive.web.thumbnails._check_ffmpeg", return_value=False)
    def test_returns_false_when_ffmpeg_missing(self, _mock):
        with tempfile.TemporaryDirectory() as tmpdir:
            source = Path(tmpdir) / "clip.mp4"
            source.write_bytes(b"\x00" * 100)
            dest = Path(tmpdir) / "out.webp"
            result = _generate_video_sync(source, dest, 320)
            self.assertFalse(result)

    def test_returns_false_on_invalid_video(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            source = Path(tmpdir) / "corrupt.mp4"
            source.write_text("not a video")
            dest = Path(tmpdir) / "out.webp"
            result = _generate_video_sync(source, dest, 320)
            self.assertFalse(result)


class TestThumbPath(unittest.TestCase):
    """Test _thumb_path output format."""

    def test_returns_webp_in_thumbs_directory(self):
        """_thumb_path returns .webp file under .thumbs/{size}/{folder}/."""
        media = Path("/media")
        result = _thumb_path(media, 320, "chat123", "photo.jpg")
        self.assertEqual(result, Path("/media/.thumbs/320/chat123/photo.jpg.webp"))

    def test_preserves_folder_structure(self):
        """_thumb_path preserves the folder subpath."""
        media = Path("/data/media")
        result = _thumb_path(media, 320, "avatars/users", "avatar_123.png")
        self.assertEqual(result, Path("/data/media/.thumbs/320/avatars/users/avatar_123.png.webp"))

    def test_strips_original_extension(self):
        """_thumb_path uses stem of original filename, not full name."""
        media = Path("/m")
        result = _thumb_path(media, 320, "f", "image.with.dots.jpeg")
        # stem = "image.with.dots" (everything before last .)
        self.assertEqual(result.name, "image.with.dots.jpeg.webp")


class TestConstants(unittest.TestCase):
    """Test module-level constants are sane."""

    def test_allowed_sizes_include_legacy_aliases(self):
        """The canonical size and the two legacy URL aliases are accepted."""
        self.assertEqual(ALLOWED_SIZES, {200, 320, 400})

    def test_webp_quality_is_reasonable(self):
        """WEBP_QUALITY is between 1 and 100."""
        self.assertGreaterEqual(WEBP_QUALITY, 1)
        self.assertLessEqual(WEBP_QUALITY, 100)

    def test_max_source_bytes_is_50mb(self):
        """_MAX_SOURCE_BYTES is 50 MB."""
        self.assertEqual(_MAX_SOURCE_BYTES, 50 * 1024 * 1024)

    def test_image_extensions_include_common_formats(self):
        """_IMAGE_EXTENSIONS includes jpg, png, gif, webp."""
        for ext in (".jpg", ".jpeg", ".png", ".gif", ".webp"):
            self.assertIn(ext, _IMAGE_EXTENSIONS)


class TestGenerateSync(unittest.TestCase):
    """Test _generate_sync blocking thumbnail generation."""

    def test_returns_false_when_source_too_large(self):
        """_generate_sync returns False when source exceeds size limit."""
        with tempfile.NamedTemporaryFile(suffix=".jpg") as src:
            source = Path(src.name)
            dest = Path(tempfile.mkdtemp()) / "out.webp"

            with patch.object(Path, "stat") as mock_stat:
                mock_stat.return_value = MagicMock(st_size=_MAX_SOURCE_BYTES + 1)
                result = _generate_sync(source, dest, 320)

            self.assertFalse(result)

    def test_creates_destination_directory(self):
        """_generate_sync creates parent directories for destination."""
        with tempfile.TemporaryDirectory() as tmpdir:
            # Create a tiny valid image using Pillow
            from PIL import Image as PILImage

            source = Path(tmpdir) / "source.png"
            img = PILImage.new("RGB", (10, 10), "red")
            img.save(source)

            dest = Path(tmpdir) / "sub" / "dir" / "thumb.webp"
            result = _generate_sync(source, dest, 320)

            self.assertTrue(result)
            self.assertTrue(dest.exists())
            self.assertTrue(dest.parent.exists())

    def test_output_is_valid_webp(self):
        """_generate_sync produces a valid WebP file."""
        with tempfile.TemporaryDirectory() as tmpdir:
            from PIL import Image as PILImage

            source = Path(tmpdir) / "source.png"
            img = PILImage.new("RGB", (500, 500), "blue")
            img.save(source)

            dest = Path(tmpdir) / "thumb.webp"
            result = _generate_sync(source, dest, 320)

            self.assertTrue(result)
            with PILImage.open(dest) as thumb:
                self.assertEqual(thumb.format, "WEBP")
                self.assertLessEqual(thumb.width, 320)
                self.assertLessEqual(thumb.height, 320)

    def test_returns_false_on_corrupt_source(self):
        """_generate_sync returns False when source is not a valid image."""
        with tempfile.TemporaryDirectory() as tmpdir:
            source = Path(tmpdir) / "corrupt.jpg"
            source.write_text("not an image")
            dest = Path(tmpdir) / "thumb.webp"

            result = _generate_sync(source, dest, 320)
            self.assertFalse(result)


class TestEnsureThumbnail(unittest.IsolatedAsyncioTestCase):
    """Test ensure_thumbnail async entry point."""

    async def test_rejects_disallowed_size(self):
        """ensure_thumbnail returns None for sizes not in ALLOWED_SIZES."""
        result = await ensure_thumbnail(Path("/tmp"), 999, "folder", "img.jpg")
        self.assertIsNone(result)

    async def test_rejects_unsupported_file(self):
        """ensure_thumbnail returns None for unsupported file types."""
        result = await ensure_thumbnail(Path("/tmp"), 320, "folder", "doc.pdf")
        self.assertIsNone(result)

    async def test_accepts_video_file_extension(self):
        """ensure_thumbnail does not reject video files by extension."""
        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            source = media_root / folder / "clip.mp4"
            source.write_bytes(b"\x00" * 100)
            result = await ensure_thumbnail(media_root, 320, folder, "clip.mp4")
            # Returns None because ffmpeg can't decode garbage, but doesn't reject on extension
            self.assertIsNone(result)

    async def test_rejects_path_traversal_in_source(self):
        """ensure_thumbnail returns None when source escapes media_root."""
        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir) / "media"
            media_root.mkdir()
            result = await ensure_thumbnail(media_root, 320, "../..", "etc_passwd.jpg")
            self.assertIsNone(result)

    async def test_returns_cached_thumbnail_if_exists(self):
        """ensure_thumbnail returns existing thumbnail without regenerating."""
        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            # Create source
            folder = "chat1"
            (media_root / folder).mkdir()
            source = media_root / folder / "img.jpg"
            source.write_text("placeholder")

            # Pre-create the thumbnail
            thumb = _thumb_path(media_root, 320, folder, "img.jpg")
            thumb.parent.mkdir(parents=True, exist_ok=True)
            thumb.write_text("cached")

            result = await ensure_thumbnail(media_root, 320, folder, "img.jpg")
            self.assertIsNotNone(result)
            thumb_path, resolved_folder = result
            self.assertEqual(thumb_path, thumb.resolve())
            self.assertEqual(resolved_folder, folder)

    async def test_returns_none_when_source_does_not_exist(self):
        """ensure_thumbnail returns None when source file is missing."""
        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            (media_root / "chat1").mkdir()
            result = await ensure_thumbnail(media_root, 320, "chat1", "missing.jpg")
            self.assertIsNone(result)

    async def test_generates_thumbnail_for_valid_source(self):
        """ensure_thumbnail generates a new thumbnail for a valid image source."""
        with tempfile.TemporaryDirectory() as tmpdir:
            from PIL import Image as PILImage

            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            source = media_root / folder / "photo.png"
            img = PILImage.new("RGB", (300, 300), "green")
            img.save(source)

            result = await ensure_thumbnail(media_root, 320, folder, "photo.png")
            self.assertIsNotNone(result)
            thumb_path, resolved_folder = result
            self.assertTrue(thumb_path.exists())
            self.assertEqual(thumb_path.suffix, ".webp")
            self.assertEqual(resolved_folder, folder)

    async def test_a_legacy_400_still_migrates_to_320_without_ffmpeg(self):
        """Existing 400px video caches are downscaled instead of re-decoded."""
        from PIL import Image as PILImage

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            source = media_root / folder / "clip.mp4"
            source.write_bytes(b"video")
            legacy = media_root / ".thumbs" / "400" / folder / "clip.webp"
            legacy.parent.mkdir(parents=True)
            PILImage.new("RGB", (400, 225), "blue").save(legacy, "WEBP")

            with patch("telegram_archive.web.thumbnails._generate_video_sync") as generate:
                result = await ensure_thumbnail(media_root, 320, folder, "clip.mp4")

            generate.assert_not_called()
            self.assertIsNotNone(result)
            dest = media_root / ".thumbs" / "320" / folder / "clip.mp4.webp"
            self.assertTrue(dest.exists())
            with PILImage.open(dest) as thumb:
                self.assertLessEqual(thumb.width, 320)
                self.assertLessEqual(thumb.height, 320)

    @unittest.skipUnless(shutil.which("ffmpeg"), "ffmpeg not installed")
    async def test_a_corrupt_legacy_400_still_falls_back_to_the_video(self):
        from PIL import Image

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir).resolve()
            folder = "chat1"
            source = media_root / folder / "clip.mp4"
            source.parent.mkdir()
            _moov_last_clip(source, pad=0)
            legacy = _thumb_path(media_root, 400, folder, source.name)
            legacy.parent.mkdir(parents=True)
            legacy.write_bytes(b"invalid WebP")

            result = await ensure_thumbnail(media_root, 320, folder, source.name)

            dest = _thumb_path(media_root, 320, folder, source.name)
            self.assertEqual(result, (dest, folder))
            with Image.open(dest) as thumb:
                thumb.load()
                self.assertEqual(thumb.format, "WEBP")
                self.assertLessEqual(max(thumb.size), 320)
            self.assertEqual(list(dest.parent.iterdir()), [dest])
            self.assertEqual(legacy.read_bytes(), b"invalid WebP")

    async def test_photo_and_video_with_the_same_stem_have_distinct_thumbnails(self):
        from PIL import Image

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = media_root / "chat1"
            folder.mkdir()
            Image.new("RGB", (400, 300), "green").save(folder / "clip.jpg")
            (folder / "clip.mp4").write_bytes(b"video")
            legacy = _thumb_path(media_root, 400, folder.name, "clip.mp4")
            legacy.parent.mkdir(parents=True)
            Image.new("RGB", (400, 225), "red").save(legacy)

            def fake_video_still(source, dest, size):
                dest.parent.mkdir(parents=True, exist_ok=True)
                Image.new("RGB", (size, 180), "blue").save(dest)
                return True

            with patch("telegram_archive.web.thumbnails._generate_video_sync", fake_video_still):
                photo = await ensure_thumbnail(media_root, 320, folder.name, "clip.jpg")
                video = await ensure_thumbnail(media_root, 320, folder.name, "clip.mp4")

            self.assertIsNotNone(photo)
            self.assertIsNotNone(video)
            self.assertNotEqual(photo[0], video[0])
            with Image.open(photo[0]) as image:
                self.assertGreater(image.getpixel((0, 0))[1], 100)
            with Image.open(video[0]) as image:
                self.assertGreater(image.getpixel((0, 0))[2], 200)

    async def test_a_legacy_200_is_not_upscaled_to_320(self):
        """The old gallery size is too soft; the source generates the 320 still."""
        from PIL import Image as PILImage

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            source = media_root / folder / "photo.png"
            PILImage.new("RGB", (400, 300), "green").save(source)
            legacy = media_root / ".thumbs" / "200" / folder / "photo.webp"
            legacy.parent.mkdir(parents=True)
            PILImage.new("RGB", (200, 150), "red").save(legacy, "WEBP")

            generated = []

            def fake_generate(source_path, dest, size):
                generated.append(size)
                dest.parent.mkdir(parents=True, exist_ok=True)
                with PILImage.new("RGB", (320, 240), "green") as image:
                    image.save(dest, "WEBP")
                return True

            with patch("telegram_archive.web.thumbnails._generate_sync", fake_generate):
                result = await ensure_thumbnail(media_root, 320, folder, "photo.png")

            self.assertEqual(generated, [320])
            self.assertIsNotNone(result)
            self.assertTrue((media_root / ".thumbs" / "320" / folder / "photo.png.webp").exists())

    async def test_a_legacy_400_photo_is_rebuilt_from_its_source(self):
        """Only video stills migrate; a photo's 400 entry is neither resized nor reused."""
        from PIL import Image as PILImage

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            PILImage.new("RGB", (400, 300), "green").save(media_root / folder / "photo.png")
            legacy = media_root / ".thumbs" / "400" / folder / "photo.webp"
            legacy.parent.mkdir(parents=True)
            PILImage.new("RGB", (400, 300), "red").save(legacy, "WEBP")

            self.assertIsNone(await ensure_thumbnail(media_root, 320, folder, "photo.png", generate=False))
            result = await ensure_thumbnail(media_root, 320, folder, "photo.png")

            self.assertIsNotNone(result)
            with PILImage.open(result[0]) as thumb:
                red, green, _ = thumb.convert("RGB").getpixel((0, 0))
            self.assertGreater(green, 100)
            self.assertLess(red, 100)

    async def test_an_unreadable_media_folder_does_not_reuse_a_legacy_400(self):
        """If the stem check cannot list the folder, the legacy still is not trusted."""
        from PIL import Image as PILImage

        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            (media_root / folder / "clip.mp4").write_bytes(b"video")
            legacy = media_root / ".thumbs" / "400" / folder / "clip.webp"
            legacy.parent.mkdir(parents=True)
            PILImage.new("RGB", (400, 225), "red").save(legacy, "WEBP")

            with (
                patch("telegram_archive.web.thumbnails.os.scandir", side_effect=PermissionError),
                patch("telegram_archive.web.thumbnails._generate_video_sync", return_value=False) as generate,
            ):
                self.assertIsNone(await ensure_thumbnail(media_root, 320, folder, "clip.mp4", generate=False))
                self.assertIsNone(await ensure_thumbnail(media_root, 320, folder, "clip.mp4"))

            generate.assert_called_once()
            self.assertFalse((media_root / ".thumbs" / "320" / folder / "clip.mp4.webp").exists())

    async def test_a_255_byte_filename_still_gets_a_thumbnail(self):
        """Adding .webp to a maximum-length name would exceed NAME_MAX, so the name is hashed."""
        from PIL import Image as PILImage

        filename = "p" * 251 + ".png"
        with tempfile.TemporaryDirectory() as tmpdir:
            media_root = Path(tmpdir)
            folder = "chat1"
            (media_root / folder).mkdir()
            PILImage.new("RGB", (400, 300), "green").save(media_root / folder / filename)

            result = await ensure_thumbnail(media_root, 320, folder, filename)

            self.assertIsNotNone(result)
            self.assertTrue(result[0].is_file())
            self.assertLessEqual(len(result[0].name), 255)
            self.assertEqual(result[0], _thumb_path(media_root, 320, folder, filename).resolve())


if __name__ == "__main__":
    unittest.main()


class TestConcurrentGenerationCollapse(unittest.IsolatedAsyncioTestCase):
    """One missing thumbnail costs one generation, no matter how many ask."""

    def setUp(self):
        import telegram_archive.web.thumbnails as mod

        mod._recent_failures.clear()
        mod._inflight_tasks.clear()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.media_root = Path(self.tmp.name)
        (self.media_root / "chat1").mkdir()
        (self.media_root / "chat1" / "photo.jpg").write_bytes(b"not-a-real-jpeg")

    async def test_concurrent_requests_to_all_size_aliases_generate_once(self):
        calls = []

        def fake_generate(source, dest, size):
            calls.append(str(dest))
            time.sleep(0.05)  # hold the window open so the duplicates really overlap
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate):
            results = await asyncio.gather(
                *(ensure_thumbnail(self.media_root, size, "chat1", "photo.jpg") for size in (200, 320, 400) * 2)
            )

        self.assertEqual(len(calls), 1)
        for result in results:
            self.assertIsNotNone(result)
            self.assertEqual(result[0].name, "photo.jpg.webp")

    async def test_concurrent_requests_share_one_failure(self):
        calls = []

        def fake_generate(source, dest, size):
            calls.append(str(dest))
            time.sleep(0.05)
            return False

        with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate):
            results = await asyncio.gather(
                *(ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg") for _ in range(6))
            )

        self.assertEqual(len(calls), 1)
        self.assertEqual(results, [None] * 6)

    async def test_distinct_thumbnails_generate_independently(self):
        (self.media_root / "chat1" / "other.jpg").write_bytes(b"x")
        (self.media_root / "chat1" / "third.jpg").write_bytes(b"x")
        calls = []

        def fake_generate(source, dest, size):
            calls.append(str(dest))
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate):
            results = await asyncio.gather(
                ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg"),
                ensure_thumbnail(self.media_root, 320, "chat1", "other.jpg"),
                ensure_thumbnail(self.media_root, 320, "chat1", "third.jpg"),
            )

        self.assertEqual(len(calls), 3)
        for result in results:
            self.assertIsNotNone(result)

    async def test_cancelled_waiter_does_not_kill_or_duplicate_the_generation(self):
        """A waiter's cancellation must stop only the WAIT: the shared task
        keeps generating, surviving waiters get its result, and a request
        arriving after the cancellation joins the same single decode (review
        finding: the lock-based version popped the in-flight entry from a
        cancelled waiter's finally and let a duplicate start)."""
        calls = []
        release = threading.Event()

        def fake_generate(source, dest, size):
            calls.append(str(dest))
            release.wait(2)
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate):
            first = asyncio.create_task(ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg"))
            second = asyncio.create_task(ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg"))
            await asyncio.sleep(0.05)  # both joined the shared generation

            second.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await second

            # A newcomer AFTER the cancellation must join, not restart.
            third = asyncio.create_task(ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg"))
            await asyncio.sleep(0.05)
            release.set()

            first_result = await first
            third_result = await third

        self.assertEqual(len(calls), 1, "cancelled waiter caused a duplicate decode")
        self.assertIsNotNone(first_result)
        self.assertIsNotNone(third_result)

    async def test_inflight_map_is_empty_after_completion(self):
        import telegram_archive.web.thumbnails as mod

        def fake_generate(source, dest, size):
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate):
            await ensure_thumbnail(self.media_root, 320, "chat1", "photo.jpg")

        self.assertEqual(mod._inflight_tasks, {})


class TestEnsureThumbnailContainment(unittest.IsolatedAsyncioTestCase):
    """Source and destination stay inside their roots, for both cache layouts.

    Layout under a temp dir: ``media`` is the media root, ``cache`` the
    THUMBNAIL_CACHE_DIR, and ``media-evil``, ``cache-evil``, ``media/.thumbs-evil``
    and ``outside`` are places a request must never reach. Each reject case
    pre-creates the thumbnail the request would return if its check were
    missing, so a None can only come from the containment check.
    """

    def setUp(self):
        import telegram_archive.web.thumbnails as mod

        mod._recent_failures.clear()
        mod._inflight_tasks.clear()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name).resolve()
        self.media = self.base / "media"
        self.cache = self.base / "cache"
        for d in ("media/chat", "media-evil/chat", "outside", "cache", "cache-evil", "media/.thumbs-evil"):
            (self.base / d).mkdir(parents=True)
        for d in ("media/chat", "media-evil/chat", "outside"):
            (self.base / d / "pic.jpg").write_bytes(b"jpeg")

    def _thumbs_root(self, cache_dir):
        return cache_dir if cache_dir else self.media / ".thumbs"

    def _cached(self, path: Path) -> Path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"webp")
        return path

    async def _get(self, folder, filename, cache_dir, generate=False):
        return await ensure_thumbnail(self.media, 320, folder, filename, cache_dir=cache_dir, generate=generate)

    async def test_plain_request_is_served(self):
        """Positive control: the layout serves a normal cached thumbnail."""
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                thumb = self._cached(self._thumbs_root(cache_dir) / "320" / "chat" / "pic.jpg.webp")
                self.assertEqual(await self._get("chat", "pic.jpg", cache_dir), (thumb, "chat"))

    async def test_dotdot_in_folder_to_sibling_with_root_prefix_is_rejected(self):
        """../media-evil shares the root's name as a prefix; still outside."""
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                # The destination of this request stays inside the thumbs root.
                self._cached(self._thumbs_root(cache_dir) / "media-evil" / "chat" / "pic.jpg.webp")
                self.assertIsNone(await self._get("../media-evil/chat", "pic.jpg", cache_dir))

    async def test_dotdot_in_filename_is_rejected(self):
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                self._cached(self._thumbs_root(cache_dir) / "320" / "chat" / "pic.jpg.webp")
                self.assertIsNone(await self._get("chat", "../../outside/pic.jpg", cache_dir))

    async def test_absolute_folder_is_rejected(self):
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                self._cached(self.base / "outside" / "pic.jpg.webp")
                self.assertIsNone(await self._get(str(self.base / "outside"), "pic.jpg", cache_dir))

    async def test_absolute_filename_is_rejected(self):
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                self._cached(self._thumbs_root(cache_dir) / "320" / "chat" / "pic.jpg.webp")
                self.assertIsNone(await self._get("chat", str(self.base / "outside" / "pic.jpg"), cache_dir))

    async def test_symlink_in_media_root_pointing_outside_is_rejected(self):
        (self.media / "chat" / "link.jpg").symlink_to(self.base / "outside" / "pic.jpg")
        (self.media / "linkdir").symlink_to(self.base / "outside", target_is_directory=True)
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                self._cached(self._thumbs_root(cache_dir) / "320" / "chat" / "link.jpg.webp")
                self._cached(self._thumbs_root(cache_dir) / "320" / "linkdir" / "pic.jpg.webp")
                self.assertIsNone(await self._get("chat", "link.jpg", cache_dir))
                self.assertIsNone(await self._get("linkdir", "pic.jpg", cache_dir))

    async def test_destination_symlink_to_sibling_with_root_prefix_is_rejected(self):
        """A thumbs folder that links to cache-evil / .thumbs-evil is outside."""
        cases = ((self.cache, self.base / "cache-evil"), (None, self.media / ".thumbs-evil"))
        for cache_dir, evil in cases:
            with self.subTest(cache_dir=cache_dir):
                size_dir = self._thumbs_root(cache_dir) / "320"
                size_dir.mkdir(parents=True, exist_ok=True)
                (size_dir / "chat").symlink_to(evil, target_is_directory=True)
                self._cached(evil / "pic.jpg.webp")
                self.assertIsNone(await self._get("chat", "pic.jpg", cache_dir))

    async def test_root_itself_counts_as_inside(self):
        """Like Path.is_relative_to, a path that resolves to the root passes."""
        (self.media / "chat" / "root.jpg").symlink_to(self.media, target_is_directory=True)
        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                thumb = self._cached(self._thumbs_root(cache_dir) / "320" / "chat" / "root.jpg.webp")
                self.assertEqual(await self._get("chat", "root.jpg", cache_dir), (thumb, "chat"))
        (self.cache / "320" / "chat" / "self.jpg.webp").symlink_to(self.cache, target_is_directory=True)
        (self.media / "chat" / "self.jpg").write_bytes(b"jpeg")
        self.assertEqual(await self._get("chat", "self.jpg", self.cache), (self.cache, "chat"))

    async def test_legacy_fallback_stays_inside_media_root(self):
        """The alternate folder is checked like the requested one."""
        alt = self.media / "-1234567890"
        alt.mkdir()
        (alt / "ok.jpg").write_bytes(b"jpeg")
        (alt / "out.jpg").symlink_to(self.base / "outside" / "pic.jpg")
        (alt / "evil.jpg").symlink_to(self.base / "media-evil" / "chat" / "pic.jpg")

        def fake_generate(source, dest, size):
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate) as gen:
                    self.assertIsNone(await self._get("1234567890", "out.jpg", cache_dir, generate=True))
                    self.assertIsNone(await self._get("1234567890", "evil.jpg", cache_dir, generate=True))
                    gen.assert_not_called()
                    result = await self._get("1234567890", "ok.jpg", cache_dir, generate=True)
                expected = self._thumbs_root(cache_dir).resolve() / "320" / "1234567890" / "ok.jpg.webp"
                self.assertEqual(result, (expected, "-1234567890"))
                self.assertEqual(gen.call_args.args[0], alt / "ok.jpg")

    async def test_symlinked_roots_are_resolved_before_the_compare(self):
        """A media root or cache dir reached through a symlink still serves.

        Each root is resolved like the path under it, so a root given as a
        symlink does not make every request look outside.
        """
        media_link = self.base / "media-link"
        media_link.symlink_to(self.media, target_is_directory=True)
        cache_link = self.base / "cache-link"
        cache_link.symlink_to(self.cache, target_is_directory=True)
        for cache_dir, real_root in ((cache_link, self.cache), (None, self.media / ".thumbs")):
            with self.subTest(cache_dir=cache_dir):
                thumb = self._cached(real_root / "320" / "chat" / "pic.jpg.webp")
                result = await ensure_thumbnail(media_link, 320, "chat", "pic.jpg", cache_dir=cache_dir, generate=False)
                self.assertEqual(result, (thumb, "chat"))

    async def test_legacy_fallback_root_itself_counts_as_inside(self):
        """Like Path.is_relative_to, an alternate that resolves to the root passes."""
        alt = self.media / "-1234567890"
        alt.mkdir()
        (alt / "root.jpg").symlink_to(self.media, target_is_directory=True)

        def fake_generate(source, dest, size):
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(b"webp")
            return True

        for cache_dir in (self.cache, None):
            with self.subTest(cache_dir=cache_dir):
                with patch("telegram_archive.web.thumbnails._generate_sync", side_effect=fake_generate) as gen:
                    result = await self._get("1234567890", "root.jpg", cache_dir, generate=True)
                expected = self._thumbs_root(cache_dir).resolve() / "320" / "1234567890" / "root.jpg.webp"
                self.assertEqual(result, (expected, "-1234567890"))
                self.assertEqual(gen.call_args.args[0], self.media)
