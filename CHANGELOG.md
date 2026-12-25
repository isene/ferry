# Changelog

## 0.3.2 (2026-12-25)

- A folder in the settings that is missing and was never synced here is made
  empty and filled. One synced before and gone now (a drive not mounted) is
  skipped with a log line, and the other folders sync as usual; before, ferry
  stopped at start.
- The log names each file sent and each delete sent, as it names arrivals.

## 0.3.1 (2026-12-25)

- `ferry` started while another ferry runs shows the folders, as
  `ferry status` does, instead of an error. A launcher entry is then useful.

## 0.3.0 (2026-12-25)

- `ferry add <path> [name]` adds a folder; a running ferry starts again by
  itself when its settings change.
- Devices with the full key share the list of folders, sealed. A device with
  `new_folders <dir>` joins a folder another device adds, as `<dir>/<name>`;
  the folders a device starts with still come from its own settings.

## 0.2.0 (2026-12-25)

- Each folder has its own key, made from the one key. `ferry key <folder>`
  prints it, and a device with only `~/.ferry/keys/<folder>` syncs that folder
  and can read no other. Files sealed by 0.1.0 do not open: upload again.
- The relay writes `~/.ferry/devices`, who is up and when each device was last
  seen, each time a device comes or goes.

## 0.1.0 (2026-12-25)

- First version: the relay (`ferry relay`, `ferry token`) and the Linux
  device (`ferry`, `ferry init`, `ferry status`).
- Files ciphered on the device; the relay keeps versions and deletes for 30
  days; conflicts keep both copies; deleted files go to the device's trash.
- `ferry token` and a deleted token line count at once: the relay reads its
  tokens for each new connection.
