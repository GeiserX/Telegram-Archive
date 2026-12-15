# Vendored API documentation assets

These files are embedded into `telegram-archive-viewer` and served same-origin
under `/docs/assets/` so `/docs` and `/redoc` work under the viewer's strict
`'self'` Content-Security-Policy with no external network requests.

## Pinned versions and sources

- **swagger-ui-dist 5.36.0** (Apache-2.0, see `LICENSE-swagger-ui`)
  - `https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui.css`
  - `https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/swagger-ui-bundle.js`
  - `https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/LICENSE`
- **redoc 2.5.4** (MIT, see `LICENSE-redoc`)
  - `https://cdn.jsdelivr.net/npm/redoc@2.5.4/bundles/redoc.standalone.js`
  - `https://cdn.jsdelivr.net/npm/redoc@2.5.4/LICENSE`

## SHA-256 checksums

```text
7eb9f5a125e4bc9b3f0b71869b66d1a3d7c501f972f53d44ef91c2ae6c5bda5e  swagger-ui.css
b164c5a22535e40dae08c00271674a67e437ec195098c55fcedf8ffac7ac3c88  swagger-ui-bundle.js
cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30  LICENSE-swagger-ui
dcaf76612bc4a3fbcc923a8966dee2f6146a5f32e5ce1b6f02dd60cbbf89500b  redoc.standalone.js
d3026d549cf68ab7355bcfa85877bf8f845b3334a7efbfdc63936432fb34ff0e  LICENSE-redoc
```
