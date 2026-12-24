# Changelog

## 0.1.0 (2026-12-25)

- First version: the relay (`ferry relay`, `ferry token`) and the Linux
  device (`ferry`, `ferry init`, `ferry status`).
- Files ciphered on the device; the relay keeps versions and deletes for 30
  days; conflicts keep both copies; deleted files go to the device's trash.
- `ferry token` and a deleted token line count at once: the relay reads its
  tokens for each new connection.
