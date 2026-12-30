# Deploying ScreenerBot on a Linux VPS

This checklist is for a headless x86_64 Linux server (Ubuntu 22.04+, Debian 12+,
RHEL/Alma/Rocky 9+, glibc 2.34 or newer). The dashboard binds to
`127.0.0.1:8080` only and is reached through an SSH tunnel; no dashboard port is
ever opened to the internet.

## 1. Server requirements

- 64-bit x86_64 or aarch64, 2+ vCPU, 4 GB RAM, 20 GB SSD.
- `timedatectl` must report a synchronized clock. Transaction building uses
  blockhashes, and a drifting clock invalidates them:

  ```bash
  timedatectl
  # System clock synchronized: yes
  # NTP service: active
  sudo timedatectl set-ntp true   # only if NTP is off
  ```

## 2. Build the binary

Build against the same glibc family the server runs. Building inside WSL2 is the
simplest path and produces a binary with the host Ubuntu's glibc.

```bash
# From a WSL2 Ubuntu 22.04+ shell (keep the checkout inside the WSL file
# system, not under /mnt/c, so the build is not slowed down by 9p):
git clone <repository> ~/Screeny
cd ~/Screeny
cargo build --release --locked
./target/release/screenerbot --version
```

The toolchain is pinned by `rust-toolchain.toml`; `rustup` installs it on the
first build. The release profile is the one this service runs.

Cross-compiling from Windows with `cross build --release --target
x86_64-unknown-linux-gnu` also works (see `Cross.toml`), but its container ships
glibc 2.31. Build inside WSL2 when the server expects the published 2.34
baseline.

## 3. Copy the binary and the configuration

```bash
# From the build machine:
scp target/release/screenerbot user@server:/tmp/screenerbot
scp deploy/screenerbot.service user@server:/tmp/screenerbot.service
scp deploy/config.vps.example.toml user@server:/tmp/config.vps.example.toml
```

On the server:

```bash
sudo useradd --system --create-home --home-dir /var/lib/screenerbot \
    --shell /usr/sbin/nologin screenerbot
sudo install -d -m 0755 /opt/screenerbot
sudo install -m 0755 /tmp/screenerbot /opt/screenerbot/screenerbot

# The base directory holds data/ (config, stores) and logs/.
sudo install -d -m 0700 -o screenerbot -g screenerbot /var/lib/screenerbot
sudo install -d -m 0700 -o screenerbot -g screenerbot /var/lib/screenerbot/data

# Copy the template and replace the placeholders before the first start.
sudo install -m 0600 -o screenerbot -g screenerbot \
    /tmp/config.vps.example.toml /var/lib/screenerbot/data/config.toml
sudoedit /var/lib/screenerbot/data/config.toml
```

The template already sets:

- `[webserver] host = "127.0.0.1"`, `port = 8080` - loopback only.
- `[helius] pure_copy_mode = true`, `sender_region = "fra"`, tip
  `0.003 SOL` (`sender_tip_lamports = 3000000`).
- `[events] record_filtering = false` - no filtering samples in `events.db`.
- `[storage_retention] enabled = true`, `retention_hours = 24`,
  `cleanup_interval_minutes = 60`.

The wallet key is encrypted by the dashboard when the wallet is imported, so
adding the wallet is the next step after the service answers.

## 4. Install and start the service

```bash
sudo install -m 0644 /tmp/screenerbot.service /etc/systemd/system/screenerbot.service
sudo systemctl daemon-reload
sudo systemctl enable --now screenerbot
systemctl status screenerbot
journalctl -u screenerbot -f
```

The unit restarts the process after 5 seconds and raises the open-file limit to
65536. It runs as the unprivileged `screenerbot` user with `UMask=0077`, a
private `/tmp`, and a read-only `/usr` and `/etc`.

## 5. Verify loopback only

```bash
ss -lntp | grep 8080
# expected: 127.0.0.1:8080, never 0.0.0.0:8080 or [::]:8080

curl -s http://127.0.0.1:8080/api/status | jq '.uptime_secs, .open_positions'
```

If `ss` shows `0.0.0.0:8080`, stop the service and fix `[webserver] host` in
`/var/lib/screenerbot/data/config.toml` before continuing.

## 6. Open the dashboard through an SSH tunnel

On the local machine:

```bash
ssh -N -L 8080:127.0.0.1:8080 <user>@<server>
```

Then open <http://127.0.0.1:8080> in the browser. The tunnel is the only way in;
do not forward the port with a proxy or a public firewall rule.

## 7. Firewall

```bash
sudo ufw default deny incoming
sudo ufw allow 22/tcp
sudo ufw enable
```

Only SSH is exposed. 8080 stays closed.

## 8. Rotate the Helius API key

The key lives in `[helius] api_key`. It is a bearer credential: anyone holding
it can spend the plan's credits.

1. Create the new key in the Helius dashboard.
2. Enter it in the dashboard (Settings -> Helius) and save, or edit
   `/var/lib/screenerbot/data/config.toml` while the service is stopped.
3. Run `sudo systemctl restart screenerbot`.
4. Revoke the old key in the Helius dashboard.
5. Never put the key in shell history, a commit, a screenshot, or a chat
   message. The config file is mode 0600 and is not part of the repository.

## 9. Confirm retention is working

The retention task runs its first pass one minute after startup and then every
`cleanup_interval_minutes`:

```bash
journalctl -u screenerbot | grep "Storage retention"
du -sh /var/lib/screenerbot/data/events.db
```

A pass logs the number of deleted events and files, the bytes reclaimed, and the
elapsed time. Events older than 24 hours are deleted in batches of 5,000 rows
with short pauses, then the freed SQLite pages are released with
`incremental_vacuum` and a WAL checkpoint. `*.bak*`, `*.old` and rotated
`*.log.*` files older than 24 hours are removed from the data and log
directories. Wallet and key material, every `config.toml` (including its
backups), `copy_tasks`, positions, and the ledger are never touched.

## 10. Updating

```bash
sudo systemctl stop screenerbot
sudo install -m 0755 /tmp/screenerbot-new /opt/screenerbot/screenerbot
sudo systemctl start screenerbot
```

Keep the previous binary until the new one answers, so a failed update can be
rolled back by putting it back. The service unit is unchanged by updates.

## 11. Migrating an existing installation

When the VPS replaces a running host instead of starting empty, carry over only
the state that cannot be rebuilt:

- `data/config.toml` - the encrypted wallet key and the Helius API key.
- `data/copy_trading.db` - copy tasks, decisions, activity, and telemetry.
- `data/positions.db` - open and closed positions.

Leave `events.db`, `ohlcvs.db`, `tokens.db`, `transactions.db`, and `pools.db`
behind. They are caches that rebuild themselves, and copying them costs time and
disk for no trading benefit.

1. Stop the source bot cleanly so SQLite checkpoints its WAL before the copy.
2. Copy the three files to `/var/lib/screenerbot/data/`. The service user owns
   the directory; `config.toml` stays mode 0600.
3. Start the service and verify that `copy_tasks.enabled` matches the source,
   the position count matches, and `/api/status` reports the expected open
   positions.
4. Keep the source installation stopped but intact until the VPS has traded
   through one full cycle. Rolling back means starting the source again.

### Latency baseline after cutover

Record the same numbers the source host logged, so a regression is visible:

- `Swap phases via ... total ...ms` lines for the execution path.
- `decode_ms`, `submit_ms`, and `confirm_ms` percentiles from `copy_decisions`.
- The `fill_price_sol / target_price_sol` ratio for new entries.

The VPS removes network jitter and improves uptime. It does not change the
router's simulate and settle time, nor the price move that happened between the
target's fill and ours; expect those to dominate the measured latency.

## Troubleshooting

- `systemctl status screenerbot` and `journalctl -u screenerbot -n 200`.
- The process lock lives in `/var/lib/screenerbot/data/.screenerbot.lock`; a
  stale lock disappears with the process that held it.
- If the dashboard answers on the server but not through the tunnel, check that
  `AllowTcpForwarding` is not disabled for the SSH account.
