# Environment decisions (resolved before Phase 0)

The three open decisions from the architecture review, now settled. Status is
recorded honestly: one is done, one is blocked on an action only you can take,
one is a deliberate deferral.

| # | Decision | Status |
|---|---|---|
| 1 | WSL2 / Linux development environment | **Blocked — needs an elevated command and a reboot from you** |
| 2 | Dedicated repository outside OneDrive | **Done and verified** |
| 3 | Defer paid Yellowstone provider | **Adopted**, with the interface kept production-ready |

---

## 1. WSL2 as the development environment

**Decision.** Development happens on Linux via WSL2, because production is
Linux (ADR-019). This removes the whole class of "works on Windows, breaks on
the server" problems, and `solana-test-validator` and LiteSVM are both
Linux-first (⚠️ their Windows support was never verified, and now does not
need to be).

### Verified prerequisites (2026-09-12)

| Check | Result |
|---|---|
| Windows build | 26200 — well above the WSL2 requirement |
| `VirtualizationFirmwareEnabled` | True |
| `HypervisorPresent` | True |
| WSL installed | **No** |
| Session running as admin | **No** |

### What you need to run

WSL installation requires elevation and a reboot, neither of which this
session can do. In an **Administrator** PowerShell:

```powershell
wsl --install -d Ubuntu-24.04
```

Reboot when it asks, then open Ubuntu once to create your Linux user.

### What I will run after that, inside WSL

```bash
sudo apt update && sudo apt install -y build-essential pkg-config libssl-dev git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

No `protoc` needed — `yellowstone-grpc-proto` vendors it ✅.

### The cross-filesystem trade-off (decided, with a revisit trigger)

WSL reads Windows files through `/mnt/c` at a significant I/O penalty, and
Rust builds are I/O heavy. Three options were considered:

| Option | Cost |
|---|---|
| **Chosen**: source stays at `C:\dev\TOOL`, and inside WSL `CARGO_TARGET_DIR` points at an ext4 path (`~/.cargo-target/TOOL`) | Slower source reads; fast artifact writes; one working copy, which this session can edit directly |
| Clone inside WSL at `~/src/TOOL`, sync via GitHub | Fastest builds, but two working copies and a sync ritual, and this session (running on Windows) could not edit it directly |
| Everything on Windows with MSVC Build Tools | No WSL needed, but development diverges from production — the thing this decision exists to prevent |

**Revisit trigger**: if a clean `cargo build` exceeds a few minutes or file
locking misbehaves under `/mnt/c`, switch to the WSL-native clone and run the
agent inside WSL. That is a config change, not an architecture change.

### Fallback if you decline WSL

Native Windows with `rustup` plus Visual Studio Build Tools (C++ workload,
several GB). Everything in Phases 0–3 would still work, but the LiteSVM and
local-validator tiers ([10-testing.md](10-testing.md) §4–5) become unverified
on Windows, and production parity is lost.

---

## 2. Dedicated repository outside OneDrive — done

| Item | Value |
|---|---|
| Location | `C:\dev\TOOL` (was `Desktop\TOOL`, inside OneDrive) |
| Remote | `https://github.com/NotFakeAdi/TOOL` — **private** |
| Branch | `main` |
| Verified | Remote intact after the move, working tree clean, commit present |

**Why it mattered.** OneDrive would have tried to sync a Rust `target/`
directory in the tens of gigabytes, rewritten on every build, on a disk with
35 GB free — and can lock files mid-build. The `.gitignore` already excludes
`target/`, `node_modules/`, `.env*`, `*.key`, `*.keystore`, `id*.json` and
`wallets/`, so a keypair cannot be committed by accident.

`breezesk` is untouched and remains your personal site repo, still holding its
uncommitted reset.

---

## 3. Deferring the paid Yellowstone provider

**Decision.** No subscription is bought until the replay and RPC pipeline
works. The Yellowstone implementation is still written to production standard
in Phase 1 — deferring the *purchase*, not the *interface*.

### How Phase 1 proceeds without an endpoint

| Capability | How it is built and tested with no paid endpoint |
|---|---|
| `ReplaySource` | Fixtures recorded from free RPC and from any trial endpoint; the determinism and ordering tests run entirely offline |
| `RpcWsSource` | Public/free RPC websockets ✅; enough to drive dev and paper at low rates |
| `YellowstoneSource` | Written in full against `yellowstone-grpc-client` 13.5 ✅; tested against a **recorded protobuf stream** played back through a local gRPC server, covering reconnect, `from_slot` replay ✅, ping/pong ✅ and `write_version` ordering ✅ |
| Normalized events | Identical across all sources ([15-ingest-and-event-model.md](15-ingest-and-event-model.md)), so switching later changes one config line |

### What stays honestly unproven until an endpoint exists

- Real delivery latency, and therefore every number in
  [11-latency.md](11-latency.md).
- Actual `from_slot` retention depth, filter-count limits and concurrent
  stream limits, which vary by provider ⚠️.
- Whether sniping or arbitrage are viable at all, since both are latency
  races.

These are listed as **known limitations** in the Phase 1 report, not quietly
skipped. Strategies that depend on them stay `off`.

### Trigger to buy

When Phases 0–5 pass and a paper run on free infrastructure shows an edge
worth chasing — or when copy trading and intel alone justify better data.
Copy trading and wallet intelligence remain viable on cheap infrastructure;
sniping and arbitrage do not.

---

## 4. Pre-Phase-0 checklist

| Item | Status |
|---|---|
| Repository outside OneDrive, pushed, private | ✅ done |
| `.gitignore` protecting keys and build output | ✅ done |
| Environment decisions documented | ✅ this file |
| WSL2 installed | ❌ **needs your elevated `wsl --install -d Ubuntu-24.04` + reboot** |
| Rust toolchain | ❌ blocked on WSL2 |
| Phase 0 started | ❌ not started |
