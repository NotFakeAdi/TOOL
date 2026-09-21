# Environment decisions

The three open decisions from the architecture review, all settled. Updated
2026-09-12 after Phase 0: the development environment is installed and
working, and the numbers below are measured rather than expected.

| # | Decision | Status |
|---|---|---|
| 1 | WSL2 / Linux development environment | **Installed and operational** (2026-09-12) |
| 2 | Dedicated repository outside OneDrive | **Done and verified** |
| 3 | Defer paid Yellowstone provider | **Adopted and approved**, with the interface built to production standard in Phase 1 |

---

## 1. WSL2 as the development environment

**Decision.** Development happens on Linux via WSL2, because production is
Linux (ADR-019). This removes the whole class of "works on Windows, breaks on
the server" problems, and `solana-test-validator` and LiteSVM are both
Linux-first (⚠️ their Windows support was never verified, and now does not
need to be).

### As installed and verified (2026-09-12)

WSL2 was installed by the operator with `wsl --install -d Ubuntu-24.04`
(elevation and a reboot are required, so this session could not do it). The
toolchain was then installed from this session and every version below was
read from the running environment.

| Component | Version |
|---|---|
| Ubuntu (WSL2) | 24.04.4 LTS (Noble Numbat) |
| Kernel | 6.18.33.2-microsoft-standard-WSL2 |
| Linux user | `breezesk`, home on ext4 |
| rustc / cargo | 1.98.1 (48a229cea / 797e8a9bc) |
| rustfmt / clippy | 1.9.0-stable / 0.1.98 |
| Toolchain | `stable-x86_64-unknown-linux-gnu` |
| gcc / GNU ld | 13.3.0 / 2.42 |
| pkg-config / OpenSSL dev | 1.8.1 / 3.0.13 |
| git (WSL) | 2.43.0 |
| Windows host | 11 build 26200, Ryzen 5 7600X, 12 threads, 31 GB RAM |

Installed with: `build-essential pkg-config libssl-dev git curl` plus
`rustup` (default profile). **Not installed, because nothing needs them yet**:
`clang`, `cmake`, `node`, Solana CLI. `protoc` is not needed at all —
`yellowstone-grpc-proto` vendors it ✅.

Measured on this environment (Phase 0): clean debug build of the workspace and
all targets **9.06 s**; full test suite **0.64 s**.

### Running cargo from an agent session

Cargo must be invoked inside WSL. Two traps, both hit during Phase 0:

1. Git Bash rewrites `/mnt/...` arguments into Windows paths. Set
   `MSYS_NO_PATHCONV=1`.
2. Nested quoting in `wsl.exe -- bash -c '...'` gets mangled and can produce
   *silently empty* output that looks like a missing toolchain. Put the
   commands in a script file and run `wsl.exe -- bash /mnt/c/.../script.sh`.

### The cross-filesystem trade-off (decided, with a revisit trigger)

WSL reads Windows files through `/mnt/<drive>` (now `/mnt/e`) at a significant I/O penalty, and
Rust builds are I/O heavy. Three options were considered:

| Option | Cost |
|---|---|
| **Chosen**: source stays on a Windows drive (`E:\dev\TOOL` since 2026-09-21, §2.2; was `C:\dev\TOOL`), and inside WSL `CARGO_TARGET_DIR` points at an ext4 path (`~/.cargo-target/TOOL`) | Slower source reads; fast artifact writes; one working copy, which this session can edit directly |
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
| Location | `E:\dev\TOOL`, WSL `/mnt/e/dev/TOOL` (see §2.2; earlier `C:\dev\TOOL`, and before that `Desktop\TOOL`, inside OneDrive) |
| Remote | `https://github.com/NotFakeAdi/TOOL` — **private** |
| Branch | `main` |
| Verified | Remote intact after the move, working tree clean, commit present |

### 2.2 Move from C: to E: (2026-09-21)

C: fell to about 21 GB free, so the repository was copied to `E:\dev\TOOL`
with `robocopy /E /COPY:DAT /DCOPY:DAT`. Verified before use: 5 015 files and
590 directories on both sides with identical SHA-256 manifests, the same HEAD
(`817bf46`) and refs, the same uncommitted changes, and `git fsck --full`
clean.

The build directory was the real consumer of C:. `CARGO_TARGET_DIR` is
`~/.cargo-target/TOOL` on WSL's ext4, and that filesystem is the
distribution's virtual disk, which lived on C:. At the operator's request
(2026-09-22):
1. The 28 GB build directory was removed. It is a regenerable cache.
2. The distribution was exported to `E:\WSL\backup\Ubuntu-24.04-2026-09-22.tar`
   (4.7 GB) as a safety copy.
3. The distribution was moved with `wsl --manage Ubuntu-24.04 --move
   E:\WSL\Ubuntu-24.04`, after `wsl --shutdown`; the first attempt hit a
   sharing violation while the VM still held the disk.

C: free went from 18.8 GB to 55.5 GB. The old `C:\dev\TOOL` copy was moved,
hash-verified, to `E:\dev\_archive\TOOL-old-C-copy-2026-09-21`, and `C:\dev`
no longer exists. Source, fixtures and build artifacts now all live on E:.
`cargo run -p xtask -- storage` measures the workspace drive, which now also
holds the build directory, and reports `/mnt/c` as the system drive.

**Why it mattered.** OneDrive would have tried to sync a Rust `target/`
directory in the tens of gigabytes, rewritten on every build — and can lock
files mid-build. The `.gitignore` already excludes `target/`,
`node_modules/`, `.env*`, `*.key`, `*.keystore`, `id*.json` and `wallets/`, so
a keypair cannot be committed by accident.

`breezesk` is untouched and remains your personal site repo, still holding its
uncommitted reset.

### 2.1 Storage ceiling: 26 GB, not 952 GB

**The free-space number WSL reports is misleading and must not be planned
against.** Inside WSL, `df` shows roughly 952 GB free on `/`. That filesystem
lives in a **sparse virtual disk backed by `C:`**, which has about **26 GB**
free. The real ceiling is the Windows host's free space, and it is shared with
everything else on the machine.

| What `df` says inside WSL | What is actually available |
|---|---|
| ext4 `/` — 1007 GB total, ~952 GB free | Bounded by `C:` free space: **~26 GB** |

Measured consumption so far: the Phase 0 build directory is **735 MB**. That
leaves plenty of headroom for building, but not for the workloads that come
later:

- **Replay fixtures.** Recorded mainnet streams are the largest artefact this
  project will produce. A busy market feed is measured in GB per hour, so a
  fixture corpus must be curated — specific scenarios, trimmed — rather than
  accumulated. Phase 1's recorder therefore writes bounded, named fixtures
  instead of continuous capture.
- **Indexing / Postgres.** When the ledger and intel arrive (Phases 4 and 7),
  the database and its WAL grow continuously.
- **Solana program dumps** for LiteSVM (Phase 2) are tens of MB each.

**No architecture change is required yet.** What changes is the planning
assumption: before Phase 1 recording begins in volume, and certainly before
Phase 4, either free space on `C:`, add a disk, or put fixtures and the
database on separate storage. The WSL virtual disk also does not shrink when
files are deleted without an explicit compaction, so reclaiming space takes a
deliberate step.

This is recorded as a known limitation in the Phase 1 report rather than left
as an assumption.

---

## 3. Deferring the paid Yellowstone provider

**Decision.** No subscription is bought until the replay and RPC pipeline
works. The Yellowstone implementation is still written to production standard
in Phase 1 — deferring the *purchase*, not the *interface*.

### How Phase 1 proceeds without an endpoint

| Capability | How it is built and tested with no paid endpoint |
|---|---|
| `ReplaySource` | Fixtures recorded from free RPC and from any trial endpoint; the determinism and ordering tests run entirely offline |
| `RpcWsSource` | **Corrected in Phase 1, and not built.** RPC websockets can deliver slots and account state (`accountSubscribe`, `programSubscribe`), but not the transaction feed: `logsSubscribe` returns logs and a signature, not account keys or instructions, so decoding a swap would need a `getTransaction` round trip per signature — impractical at 100 requests/10s ✅. It was therefore never a viable paper-trading feed, and building it in Phase 1 would have added dependencies for a component that cannot do the job claimed for it. Deferred to the phase that actually needs account-level fallback. |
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
| WSL2 installed and operational | ✅ done (§1) |
| Rust toolchain | ✅ 1.98.1 in WSL |
| Phase 0 | ✅ complete and approved — `8ff2d1e`, report at [phases/00-foundations.md](phases/00-foundations.md) |
| CI executed for real | ✅ run 34691510124 on `06df00c`, success |
| Storage ceiling understood | ✅ §2.1 — 26 GB on the host, not the 952 GB WSL reports |

Deferrals approved by the operator on 2026-09-12: TypeScript tooling waits
until the API/dashboard exists (no empty toolchain), `DataSource::next`
becomes async in Phase 1 as an ingest-internal change, and the paid
Yellowstone provider stays deferred while the interface is built in full.

---

## 5. Fixtures, program dumps and storage (Phase 2)

### 5.1 Recording

Fixtures come from the **free public RPC** (`https://api.mainnet-beta.solana.com`),
approved for fixture recording only — it is not an ingest path and none of its
timings are latency evidence. The recorder paces requests at 250 ms and
retries rate-limit responses.

```bash
cargo build -p tool-fixture-recorder
R=$CARGO_TARGET_DIR/debug/fixture-recorder
$R sample       fixtures/mainnet/pump/sample 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P 200
$R successful   <out-dir> <program> <count>          # RPC err == null
$R invoking     <out-dir> <program> <count>          # succeeded and invoked the program
$R failing      <out-dir> <program> <count>          # failed and invoked the program
$R failing-code <out-dir> <program> <count> 6001,6002 # failed with one of these custom codes
$R accounts     <out-file> <address>...              # one getMultipleAccounts, one slot
$R program      fixtures/programs <name> <program-id> # loader-v3 program data, ELF-trimmed
```

Each corpus directory holds `manifest.json` (endpoint, methods and
parameters, selection rule, scanned and dropped counts, slot range, and a
blake3 per file). Tests refuse unlisted or modified files, and
`.gitattributes` keeps fixtures byte-exact in git (ADR-031).

Program dumps strip the 45-byte loader-v3 header and trim the program data to
the end of the ELF section-header table: the remaining bytes of the program
data account are zero padding (the five dumps total 4 529 848 bytes, from 24 120 582 bytes of program data).
No Solana CLI is involved.

### 5.2 Storage monitoring

```bash
cargo run -p xtask -- storage
```

reports free space on the Windows host drive (`/mnt/c`, the real ceiling —
§2.1), the size of the build directory and of `fixtures/`, and **fails below
8 GiB free** (warns below 15 GiB). The recorder checks the same floor before
every write and caps one run at 64 MiB. Phase 2 measurements are in the phase
report §7.

### 5.3 Execution tests

`cargo test -p tool-adapter-conformance` runs adapter-built swaps in LiteSVM
against `fixtures/programs/*.so` and recorded account snapshots — no
validator, no network, no keys (ADR-030).
