# Security Policy

## Report a vulnerability

Please do not open a public issue. Use
[GitHub's private reporting form](https://github.com/mur-run/mur/security/advisories/new).

Include:
- what an attacker can do, and what they need first
- steps to reproduce
- the output of `mur --version`, and your operating system

We keep the report private until a fix is released, then publish an advisory.
Tell us if you want to be credited.

## Supported versions

Fixes go into the latest release. Please check that the problem is still there
after you update.

## In scope

- an agent getting past its sandbox or its granted permissions
- one agent reading or changing another agent's private data
- leaks of credentials or signing keys
- actions that run without the approval they need
- tampering with releases, updates, or installed skills and MCP servers

How the protections are meant to work, and their known limits, is described in
[Security and permissions](docs/guide/security.md).
