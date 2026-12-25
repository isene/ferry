# ferry

<img src="img/ferry.svg" align="right" width="150">

**Folder sync through one relay you run, sealed on each device.**

![Rust](https://img.shields.io/badge/language-Rust-orange) ![Unlicense](https://img.shields.io/badge/license-Unlicense-green) ![Platform](https://img.shields.io/badge/platform-Linux-blue) ![Stay Amazing](https://img.shields.io/badge/Stay-Amazing-important) [![Energy class A](https://raw.githubusercontent.com/isene/grade/HEAD/badges/A.svg "Energy class A")](https://github.com/isene/grade#grades-measured)

Every device talks only to the relay, so there is no device discovery, no port
opening at home and no hole punching. Part of the
[Fe₂O₃ Rust terminal suite](https://github.com/isene/fe2o3).

- **Ciphered on the device.** Files leave a device sealed with
  XChaCha20-Poly1305. The relay stores sealed bytes under random-looking names;
  it never sees a file name or a byte of content. Each folder has its own key,
  so a device can be given some folders and stay unable to read the rest.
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

Everyone runs their own relay. Any small Linux server with a domain name will
do: the relay needs little memory, and its disk keeps your files plus 30 days
of old versions.

On the relay, put the `ferry-linux-*` binary from the releases in your PATH as
`ferry`, then:

```bash
ferry token laptop        # prints the laptop's token; one per device
ferry token phone
ferry relay               # listens on 127.0.0.1:7788
```

To start it at boot, a systemd unit such as `/etc/systemd/system/ferry.service`
(change `User` to yours):

```ini
[Unit]
Description=ferry relay
After=network.target

[Service]
User=alice
ExecStart=/usr/local/bin/ferry relay
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Then `systemctl enable --now ferry`. Without root, a crontab line does the
same: `@reboot ferry relay >> ~/ferry-relay.log 2>&1`.

Put the relay behind nginx with a TLS certificate (Let's Encrypt's `certbot`
makes one), or behind any proxy that passes WebSockets:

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

`ferry status` shows each folder with its file count and last change. So does
`ferry` while another ferry already runs.

### Adding a folder

```bash
ferry add ~/Music            # the name is "Music"; ferry add ~/.notes gives "notes"
```

The running ferry starts again with the new folder. A device with a
`new_folders` line in its settings joins it by itself, as a folder of the
same name in that place:

```
new_folders ~/Sync
```

Any other device logs the new folder's name; `ferry add <path> <name>` there
syncs it. The list of folders travels sealed like every file, in a folder of
ferry's own (`~/.ferry/shared`).

### A device that may read only some folders

A server that makes or uses the files of one folder needs that folder and no
other. On a device with the full key, print the folder's own key and put it in
`~/.ferry/keys/<folder>` on the server, with no `~/.ferry/key` there:

```bash
ferry key news | ssh alice@example.org 'umask 077; mkdir -p ~/.ferry/keys; cat > ~/.ferry/keys/news'
```

The server can then sync `news`; a folder it has no key for, it refuses.

## Settings on the relay

`~/.ferry/relay`:

```
listen 127.0.0.1:7788
keep_days 30
token 3f9c... laptop
token 81ab... phone
```

The relay writes `~/.ferry/devices` each time a device comes or goes, one line
per device: `laptop up`, or `phone down 1766650000` with the time it was last
seen. A program on the relay's host can read it to tell who is online.

## What is skipped

Syncthing's own files (`.stversions`, `.stfolder`, `.stignore`, conflict
copies), symlinks, empty folders and files over 64 MB. So ferry can run beside
Syncthing on the same folders.

## Licence

Public domain ([Unlicense](LICENSE)).
