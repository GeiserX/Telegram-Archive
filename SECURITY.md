# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| 10.x (branch `main`) | Yes. This is the current supported release line: every fix lands there. |
| 9.x (branch `release/9.x`, Docker tag `:9`) | Critical and security fixes only, and no new features. This is the Python maintenance and rollback line for people who are moving from 9.x. We have not set an end date and promise none. |
| Below 9 | No. |

A fix ships in a new release of its line, never in an old tag. Update to the newest
release of your line to get it. The [Releases](https://github.com/GeiserX/Archive-TG/releases)
page lists them all.

## Reporting a Vulnerability

If you discover a security vulnerability in Archive-TG, please report it responsibly.

**Do NOT open a public GitHub issue for security vulnerabilities.**

Instead, please use one of the following methods:

1. **GitHub Security Advisories** (preferred): [Report a vulnerability](https://github.com/GeiserX/Archive-TG/security/advisories/new)
2. **Email**: Send details to sergio@geiser.cloud

### What to Include

- Description of the vulnerability
- Steps to reproduce
- Potential impact
- Suggested fix (if any)

### What to Expect

- **Acknowledgment** within 48 hours
- **Status update** within 7 days
- **Fix timeline** depending on severity (critical: ASAP, high: 7 days, medium: 30 days)

### Scope

The following are in scope:

- Authentication bypass in the web viewer
- SQL injection in database queries
- Path traversal in media file serving
- Exposure of Telegram session data or API credentials
- Docker image vulnerabilities

### Out of Scope

- Vulnerabilities in upstream dependencies (report those to the respective projects)
- Denial of service through expected resource usage
- Issues requiring physical access to the host machine

## Security Best Practices for Users

- Never expose the backup container's Telegram session files
- Use strong passwords for the web viewer's basic authentication
- Run the viewer behind a reverse proxy with TLS
- Keep your Docker images updated
- Do not share your `API_ID` / `API_HASH` credentials publicly
