# Security Policy

## Supported versions

| Version | Supported |
| --- | --- |
| Latest release | Yes |
| Older releases | No |

## Report a vulnerability

Report privately through GitHub Security Advisories: open the repository's
**Security** tab and select **Report a vulnerability**. Do not open a public
issue for a suspected vulnerability.

Include:

- the affected crate and version, or the commit
- the operating system, architecture, and PHP version of the static prefix
- the steps or a minimal program that reproduces the problem
- the impact you observed or expect

## PHP security floor

Ripht builds, tests, and releases only PHP at or above its branch's security
floor, the newest patch release of each supported branch (`PHP_SECURITY_FLOOR`
in `ripht-runtime-manifest`); the build refuses an older PHP.
