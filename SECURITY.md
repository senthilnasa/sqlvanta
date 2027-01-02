# Security policy

SQLvanta stores database passwords, so reports about its security are very welcome.

## Report a problem

**Please do not open a public issue.** Use
[Report a vulnerability](https://github.com/senthilnasa/sqlvanta/security/advisories/new), which only the maintainer can read.
Describe what an attacker could do, the steps to see it, the version (Help > About) and your system. Leave out real
passwords, host names and data.

SQLvanta is maintained by one person in their free time. You will get an answer as soon as possible, and credit in the
release notes if you want it.

## Supported versions

Fixes go into the next release. Only the [latest release](https://github.com/senthilnasa/sqlvanta/releases/latest) is supported.

## What counts

- Reading saved passwords, the vault or a job's secrets without the right to
- Passwords in logs, error messages, exports or what is sent to an AI service
- An AI app that changes or reads something you did not allow
- SQL built from unquoted input, or a file or server that makes SQLvanta run code
- TLS, SSH or HTTP tunnel checks that can be avoided

A program that already runs with your user account can do what you can do; that alone is not a vulnerability.
