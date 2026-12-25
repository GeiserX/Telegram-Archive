"""The export dialog sends the parameters the export route reads."""

import re

from page import CRATES, INDEX_HTML, rust_strings

# What the export route accepts: MEDIA_KINDS and MAX_FILE_MB_LIMIT in
# rust/crates/ta-export/src/filters.rs.
MEDIA_KINDS = ("photo", "video", "voice", "video_note", "gif", "sticker", "file")
MAX_FILE_MB_LIMIT = 3900


class TestTheDialog:
    def test_run_export_sends_the_parameters_the_route_reads(self):
        """The dialog's request, as ``runExport`` builds it, names what ``export_chat`` parses."""
        template = INDEX_HTML.read_text(encoding="utf-8")
        start = template.index("const runExport = async () => {")
        body = template[start : template.index("const resp = await fetch(url", start)]
        for name in ("'format', 'html'", "'media'", "'max_file_mb'", "'players'", "'from'", "'to'"):
            assert f"params.set({name}" in body, name
        assert "exportPlayers.value ? 'true' : 'false'" in body
        assert 'min="1" max="3900"' in template
        assert f"mb <= {MAX_FILE_MB_LIMIT}" in template
        filters = (CRATES / "ta-export/src/filters.rs").read_text(encoding="utf-8")
        assert f"pub const MAX_FILE_MB_LIMIT: u64 = {MAX_FILE_MB_LIMIT};" in filters
        # Every kind the route knows, in its order, and all but files ticked.
        kinds = re.findall(r"\{ value: '(\w+)', label: '[^']+', on: (true|false) \}", template)
        assert [name for name, _on in kinds] == list(MEDIA_KINDS)
        assert rust_strings("ta-export/src/filters.rs", "MEDIA_KINDS") == list(MEDIA_KINDS)
        assert [name for name, on in kinds if on == "false"] == ["file"]
