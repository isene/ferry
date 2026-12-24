# ferry

Folder sync through one relay you run. Every device talks only to the relay,
so there is no device discovery, no port opening at home and no hole punching.

- **Ciphered on the device.** Files leave a device sealed with
  XChaCha20-Poly1305. The relay stores sealed bytes under random-looking names;
  it never sees a file name or a byte of content.
- **Nothing is lost.** A delete is a record, never a silent removal. The relay
  keeps old versions for 30 days, and a device moves a file another device
  deleted into `~/.ferry/trash/` first.
- **Both copies on a conflict.** When two devices change one file, the newest
  keeps the name and the other becomes `name (conflict, device, date).ext`.
- **Cheap while idle.** One sleeping connection to the relay and an inotify
  watch on each folder. A device does no work until a file changes, apart from
  one ping every 15 minutes.
- One static Linux binary for the relay and the devices.

## Set up

On the relay (any server with a web server in front for TLS):

```bash
ferry token laptop        # prints the laptop's token; one per device
ferry relay               # listens on 127.0.0.1:7788
```

Put the relay behind nginx, or any proxy that passes WebSockets:

```nginx
location /ferry {
    proxy_pass http://127.0.0.1:7788;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_read_timeout 3600s;
}
```

On the first device:

```bash
ferry init                # makes ~/.ferry/key and ~/.ferry/config
scribe ~/.ferry/config    # the relay, the token, the folders
ferry                     # syncs until stopped
```

Copy `~/.ferry/key` to every other device: all devices share one key, and the
relay never has it. A folder's name must be the same on every device; its path
may differ.

```
relay wss://example.org/ferry
token 3f9c...
device laptop
folder notes ~/.notes
folder tasks ~/.tasks
```

`ferry status` shows each folder with its file count and last change.

## Settings on the relay

`~/.ferry/relay`:

```
listen 127.0.0.1:7788
keep_days 30
token 3f9c... laptop
token 81ab... phone
```

## What is skipped

Syncthing's own files (`.stversions`, `.stfolder`, `.stignore`, conflict
copies), symlinks, empty folders and files over 64 MB. So ferry can run beside
Syncthing on the same folders.

## Licence

Public domain ([Unlicense](LICENSE)).
