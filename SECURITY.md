# Security policy

## Supported versions

Turbobook ships stable CLI releases (`v0.2.x` via `scripts/install.sh`) alongside active `v0.3.0-beta.x` prereleases for the CLI and native macOS app.

| Release channel | Supported | Where fixes land |
| --- | --- | --- |
| `main` / latest `v0.3.0-beta.x` | Yes | Next beta prerelease and `main` |
| Latest stable release (`v0.2.x`) | Critical security fixes | New stable patch release (or next stable release once `v0.3.0` is GA) |
| Older tags and betas | No | Upgrade to the latest stable or beta release |

## Reporting a vulnerability

Please do not open a public issue for a security problem.

Report it privately through GitHub instead: open the [Security tab](https://github.com/fntune/turbobook/security) of this repository and choose **Report a vulnerability**. GitHub's guide to [privately reporting a security vulnerability](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability) walks through the form.

Include what you can of:

- the version or commit you tested,
- your OS, Python version, and execution backend (local Python, Docker sandbox, SSH, or Colab),
- steps to reproduce, and what an attacker could do with it.

Replies and updates come in the private advisory thread on GitHub. When a fix ships, the advisory is published and you can be credited in it if you want.

## Scope & security boundaries

### Out of scope

- **Running untrusted notebook code locally:** Local Python cells execute with your OS user's permissions, the same as running `python` yourself. Opening an untrusted `.tb` or `.ipynb` file and choosing to execute its cells is not a vulnerability in Turbobook.

### In scope

- **File handling, Unix sockets, and local state:** Atomic saves, symlink / `O_NOFOLLOW` handling, Unix socket permissions (`0o600` / user-only runtime and state directories), recovery journals, and worker IPC framing.
- **Docker sandbox (`--sandbox`):** Container isolation guarantees for sandboxed sessions and Explore experiments (non-root execution, no host mounts, no external network access).
- **Remote SSH connections:** OpenSSH transport invocation, remote argument quoting, session isolation, and preventing unintended local/remote credential leakage.
- **Google Colab & Google Drive integration:** OAuth token / OS keyring storage, token redaction in logs and outputs, API request boundaries, and file upload/download path confinement.
- **MCP server & managed agent approvals:** `--scope-file` ownership and permission checks (`0o600`, `O_NOFOLLOW`), turn lease locking, project workspace path containment, Ask/Explore/Live approval enforcement, and preventing unapproved code execution or branch deletion.
- **Mac App Store sandbox:** App Sandbox entitlements, bundled Python interpreter isolation, and scoped file access behavior.
- **SQL connections & privacy:** Credential resolution (`password_env` / `password_cmd`), secret redaction in error output and metadata responses, and opt-in analytics enforcement (`DO_NOT_TRACK=1` / consent checks).
