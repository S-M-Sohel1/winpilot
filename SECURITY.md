# Security

winpilot lets an AI read and control the apps on a Windows PC, so security problems matter.

## Reporting a problem

Please don't open a public issue. Use **Report a vulnerability** on the repository's
Security tab, which sends a private report.

Useful things to include: what an attacker could do, the steps to reproduce it, and the
winpilot version or commit.

## What counts

For example:

- Getting past the confirm popup for risky actions, or answering it for the user.
- Stopping Esc twice from halting winpilot.
- Reading or controlling an app on the block list.
- Text in a window or web page that makes winpilot act without the user asking
  (prompt injection that bypasses the safety rules).
- API keys leaking out of Windows Credential Manager, logs or files.

Ordinary bugs go in normal issues.
