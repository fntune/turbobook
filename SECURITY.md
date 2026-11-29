# Security policy

## Supported versions

turbobook is in alpha. Security fixes go into the latest release and `main`.

## Reporting a vulnerability

Please do not open a public issue for a security problem.

Report it privately through GitHub instead: open the [Security tab](https://github.com/fntune/turbobook/security) of this repository and choose **Report a vulnerability**. GitHub's guide to [privately reporting a security vulnerability](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability) walks through the form.

Include what you can of:

- the version or commit you tested,
- your OS and Python version,
- steps to reproduce, and what an attacker could do with it.

Replies and updates come in the private advisory thread on GitHub. When a fix ships, the advisory is published and you can be credited in it if you want.

## Scope

turbobook runs the code in your notebook cells with your user's permissions, the same as running `python` yourself, so opening a notebook you don't trust and running its cells is not a vulnerability in turbobook. Problems in how turbobook itself handles files, its Unix socket or the Python runtime are in scope.
