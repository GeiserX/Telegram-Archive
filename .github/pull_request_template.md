## Summary

<!-- Describe the change in one or two bullets. Use only fake examples. -->

-

## Type of Change

- [ ] Bug fix
- [ ] New feature
- [ ] Breaking change
- [ ] Documentation update
- [ ] Infrastructure or CI change

## Archive and Database Changes

<!-- State what this change deletes, overwrites and forgets, in that order. Say "nothing" where applicable. -->

-

<!-- For database changes, follow the database checklist in docs/development.md. -->

- [ ] Queries respect account boundaries and use marked chat IDs.
- [ ] Inserts and updates apply the same conversions, including UTC timestamps.
- [ ] Schema changes in `ta-db` work on fresh and existing SQLite and PostgreSQL archives, including a second migration.
- [ ] Any new or wider removal keeps data by default, has a documented setting and has explicit maintainer approval.

## Testing

<!-- List the commands you ran, manual checks and any skips. See docs/development.md for CI commands. -->

- [ ] Rust tests, rustfmt and Clippy
- [ ] Page and repository tests, Ruff lint and format
- [ ] Strict docs build and site checks
- [ ] Manual checks

## Security Checklist

- [ ] No secrets, personal information or private deployment details appear in the changes or PR.
- [ ] Logs omit message content and hide chat and topic IDs and titles by default.
- [ ] Inputs are validated and access checks cover authentication and authorization.

## Deployment Notes

<!-- List any steps an operator must take. -->

-
