# Non-Root Trust-Plane Sandbox Guide

Operator reference for isolating `$RIFF_HOME` from coding-agent processes on Linux so unattended agents cannot weaken their own verification harnesses, contracts, receipts, or policy rules.

## Threat Model

`riff` stores its control plane outside every repository under `$RIFF_HOME` (default `~/.riff`):

| Path | Security Role | Impact if Agent Runs as `root` or Same Writable UID |
|---|---|---|
| `$RIFF_HOME/policy.toml` | Host-only Autonomy Governor (`kill_switch`, `deny`, `require_approval`) | Agent disables `kill_switch` or deletes `deny` / `require_approval` rules |
| `$RIFF_HOME/state/approvals.json` | Human-only approval & capability lease ledger (`riff approve`) | Agent injects self-approvals or forged capability leases |
| `$RIFF_HOME/state/trusted_harnesses.json` | Harness SHA-256 trust ledger, locked contract hashes, and receipt authenticity ledger | Agent trusts a weakened `.riff/verify.toml`, unlocks `.riff/contract.toml`, or forges a `PASS` receipt |
| `$RIFF_HOME/harnesses/` | Host-side synced verification harnesses & helper scripts (`riff verify vault sync`) | Agent weakens synced vault probes before delivery gates execute |
| `$RIFF_HOME/keys/` | Search/fetch provider API keys (`0600`) | Agent exfiltrates or tampers with host credentials |

When a coding agent runs as `uid=0 (root)` (for example in a root shell or root container), OS file permissions provide zero isolation: the agent inherits `CAP_DAC_OVERRIDE` and can directly modify every file under `$RIFF_HOME`. Even running as a single non-root user with `0700` `$RIFF_HOME` only blocks *other* users—any shell tool executed by the agent under the same UID still holds write access. True OS-enforced separation requires running the agent under a dedicated non-root UID while keeping `$RIFF_HOME` trust-plane files owned by the human operator (`root` or a separate operator account).

## Opt-In Linux Setup (`riff-agent` + Human-Owned `$RIFF_HOME`)

### 1. Create a dedicated agent user and read-only trust-plane group

```bash
sudo groupadd --system riff-read
sudo useradd --system --create-home --shell /bin/bash \
  --groups riff-read riff-agent
```

### 2. Provision human-owned `$RIFF_HOME`

Place the shared host trust plane in `/var/lib/riff` (or `/etc/riff`) owned by `root:riff-read`, granting `riff-agent` read-only traversal to config and synced harnesses while keeping policy, approval ledgers, and keys human-only:

```bash
sudo install -d -o root -g riff-read -m 0750 /var/lib/riff
sudo install -d -o root -g riff-read -m 0750 /var/lib/riff/harnesses
sudo install -d -o root -g riff-read -m 0750 /var/lib/riff/state
sudo install -d -o root -g root      -m 0700 /var/lib/riff/keys

# Read-only config & synced harnesses (agent can read, never write)
sudo install -o root -g riff-read -m 0640 /path/to/config.json /var/lib/riff/config.json
sudo chown -R root:riff-read /var/lib/riff/harnesses
sudo find /var/lib/riff/harnesses -type d -exec chmod 0750 {} +
sudo find /var/lib/riff/harnesses -type f -exec chmod 0640 {} +

# Human-only secrets, policy, and approval ledger (0700/0600 root:root)
sudo chmod 0700 /var/lib/riff/keys
sudo find /var/lib/riff/keys -type f -exec chmod 0600 {} +
sudo install -o root -g root -m 0600 /path/to/policy.toml /var/lib/riff/policy.toml
sudo touch /var/lib/riff/state/approvals.json /var/lib/riff/state/trusted_harnesses.json
sudo chown root:root /var/lib/riff/state/approvals.json /var/lib/riff/state/trusted_harnesses.json
sudo chmod 0600 /var/lib/riff/state/approvals.json /var/lib/riff/state/trusted_harnesses.json
```

> **In-process hook vs. supervisor mode note:**
> - **Supervisor / host-side hook runner (strictest):** Keep `policy.toml`, `state/approvals.json`, `state/trusted_harnesses.json`, and `keys/` at `0600`/`0700` `root:root`. The human operator or privileged host supervisor invokes `riff policy check`, `riff verify trust`, `riff verify vault sync`, and `riff approve`, so `riff-agent` can neither read secrets nor alter ledgers.
> - **In-process agent hooks (`riff hook pretooluse` / `riff verify gate` running as `riff-agent`):** Grant group read-only (`root:riff-read`, `0640`) to `policy.toml` and `state/trusted_harnesses.json` so `riff` inside the agent process can evaluate rules and verify receipts while `riff-agent` still cannot modify them. Keep `keys/` `0700 root:root` (inject only needed API keys via environment or a separate proxy) and create agent-writable scratch subdirs only for non-trust runtime files:
>   ```bash
>   sudo install -d -o riff-agent -g riff-agent -m 0700 \
>     /var/lib/riff/state/sessions \
>     /var/lib/riff/state/gates \
>     /var/lib/riff/state/telemetry
>   ```

### 3. Point `riff-agent` at `$RIFF_HOME` and grant workspace ownership only

```bash
# Export RIFF_HOME for riff-agent shells
echo 'export RIFF_HOME=/var/lib/riff' | sudo tee /home/riff-agent/.profile >/dev/null
sudo chown riff-agent:riff-agent /home/riff-agent/.profile

# Grant write access ONLY to the target repository / worktree
sudo chown -R riff-agent:riff-agent /srv/workspaces/my-repo
```

### 4. Verify isolation with `riff doctor --trust-plane`

Run the read-only trust-plane audit as `riff-agent`:

```bash
sudo -u riff-agent env RIFF_HOME=/var/lib/riff riff doctor --trust-plane
```

Expected healthy checks:
- `[ok  ] trust_plane process_uid` — `running as non-root uid=<N>`
- `[ok  ] trust_plane riff_home_isolation` — `owner-separated non-root trust plane` (no group/world-writable `0022` bits)
- `[ok  ] trust_plane policy_governor` — `valid (...; N rule(s); kill_switch=false)` (note: if `policy.toml` is `0600 root:root` in supervisor mode, run the policy check from the human/root operator shell: `RIFF_HOME=/var/lib/riff riff policy status`)

Combine with `--hygiene` and `--json` for scheduled read-only audits:

```bash
sudo -u riff-agent env RIFF_HOME=/var/lib/riff riff doctor --trust-plane --hygiene --json
```

## Operator Workflows Under Non-Root Isolation

### Approvals and Capability Leases (`riff approve --lease`)

Always run `riff approve`, `riff verify trust`, `riff contract lock`, and `riff policy revoke` from the **human operator shell** (never inside an agent session; `riff` fails closed when coding-agent session environment variables are present):

```bash
# Single-use digest-bound approval (default TTL 300s)
sudo RIFF_HOME=/var/lib/riff riff approve <digest> \
  --ttl-secs 300 --cwd /srv/workspaces/my-repo --note "approved migration"

# Capability-scoped lease for a require_approval rule (max TTL 86400s / 24h)
# Leases NEVER bypass kill_switch = true or deny rules.
sudo RIFF_HOME=/var/lib/riff riff approve --lease \
  --rule release_publish \
  --prefix "cargo publish --dry-run" \
  --ttl-secs 3600 \
  --cwd /srv/workspaces/my-repo \
  --note "1h dry-run batch window"

# Inspect active approvals/leases or revoke immediately
sudo RIFF_HOME=/var/lib/riff riff policy status
sudo RIFF_HOME=/var/lib/riff riff policy leases
sudo RIFF_HOME=/var/lib/riff riff policy revoke --lease <lease-id-or-rule> --cwd /srv/workspaces/my-repo
```

### SSH Agent Forwarding and Remote Verification Offload (`verify.remoteRunner`)

- **Never copy operator SSH keys** into `/home/riff-agent/.ssh/` or share a read-write `~/.ssh` bind mount.
- Provision a dedicated non-privileged SSH key for the remote build host with a short lifetime in a dedicated `ssh-agent` (`ssh-add -t 3600 ~/.ssh/riff-build-ed25519`), or use host-side SSH forced commands / restricted build-user accounts.
- Pin remote host keys in `/home/riff-agent/.ssh/known_hosts` (`StrictHostKeyChecking yes`) and point `$RIFF_HOME/config.json` `verify.remoteRunner` at the non-root remote build target (`host`, `remoteRiffBin`, `remoteRootDir`, `timeoutSecs`).

### Docker and Headless/Headed Chrome Without Granting Root

- **Never add `riff-agent` to the host `docker` group.** Host Docker socket access (`/var/run/docker.sock`) is equivalent to passwordless `root` (`docker run -v /var/lib/riff:/mnt ...` immediately defeats `$RIFF_HOME` ownership).
- **Safe container builds/tests:**
  - Install **rootless Docker** (`dockerd-rootless.sh`) or **rootless Podman** under `riff-agent`, where container UIDs map inside `riff-agent`'s user namespace and cannot modify `root`-owned `/var/lib/riff`.
  - Alternatively, start backing test services (Postgres, Redis, Mock APIs) as operator-managed systemd/Docker units bound strictly to `127.0.0.1` so `riff-agent` talks to them only over loopback TCP.
- **Safe Chrome / CDP verification:**
  - **Local headless Chrome:** Run `google-chrome --headless=new` as `riff-agent` with unprivileged user namespaces enabled so Chromium's native sandbox works without `root` and without `--no-sandbox`.
  - **Attached headed Chrome via loopback CDP:** Run a persistent headed Chrome container/service under the operator account publishing CDP only on `127.0.0.1:9222`, and set `verify.browser.headedCdpUrl = "http://127.0.0.1:9222"` (plus `verify.browser.headedProxyBindIp` when bridging across a Docker bridge) in read-only `$RIFF_HOME/config.json`. `riff-agent` drives browser verification over loopback CDP without Docker socket or root access.
