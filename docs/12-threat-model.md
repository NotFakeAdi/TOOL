# Security threat model

Scope: the platform, its host, its dependencies and its operator workflow.
The asset that matters is **the ability to sign a transaction**; everything
else is secondary.

---

## 1. Assets and trust boundaries

| Asset | Worst case if lost |
|---|---|
| Trading wallet private keys | Total loss of those wallets' funds |
| Treasury key (offline) | Total loss of everything |
| Keystore passphrase | Same as the keys |
| Engine host | Keys in memory, signing on demand |
| Database | Strategy intelligence and history; no direct fund loss |
| API token | Ability to change modes and limits — bounded by config maxima |
| Provider credentials | Data theft, service disruption, doctored data |

```mermaid
flowchart LR
  subgraph T1[Trust boundary 1: engine host]
    K[keystore + keys in memory]
    E[engine]
  end
  subgraph T2[Trust boundary 2: internal services]
    DB[(Postgres)]
    N[(NATS)]
    API[api]
  end
  subgraph T3[Trust boundary 3: operator]
    D[dashboard/browser]
  end
  subgraph T4[Trust boundary 4: hostile world]
    P[providers]
    C[chain data, token metadata]
    DEP[dependencies]
  end
  T4 -->|data only, never instructions| T1
  T3 -->|bounded control commands| T2
  T2 -->|control only| T1
  T1 -->|facts| T2
```

**The rule that organizes everything**: data crossing inward from T4 is
*input to be validated*, never instruction. Nothing that arrives from a
provider, a chain account, or token metadata can cause an action on its own.

---

## 2. Adversaries

| Adversary | Capability | Motivation |
|---|---|---|
| Opportunistic remote attacker | Scans for exposed ports, weak tokens | Steal funds |
| Malicious token deployer | Deploys hostile mints and pools | Trap buyers (honeypots, hooks, fee traps) |
| Competing trader | Observes on-chain behaviour | Predict and exploit our patterns |
| Compromised dependency | Runs code in our build or process | Steal keys |
| Compromised provider | Sees our traffic, can doctor data | Steal information, induce bad trades |
| Local malware on the dev machine | Reads files, clipboard | Steal keys or the passphrase |
| The operator (mistakes) | Full authority | Accidental loss |

---

## 3. Threats and mitigations

### 3.1 Key theft

| Threat | Mitigation |
|---|---|
| Key in a log, error, panic message or metric | Key types have no `Debug`/`Display`/`Serialize`; log-scraping test ([06-keys-and-signing.md](06-keys-and-signing.md) §7) |
| Key in environment variables | Not supported by design; config accepts a keystore reference only |
| Key in the database or on the bus | No schema field and no message field exists for one |
| Keystore synced to cloud storage | Keystore lives outside the repo and outside OneDrive; startup refuses world-readable permissions |
| Memory scraping / core dump | Zeroizing memory; core dumps disabled on the production host |
| Attacker with host access | Assume total loss → treasury separation caps exposure; rotation procedure documented |

### 3.2 Unauthorized signing

| Threat | Mitigation |
|---|---|
| Compromised API tells the engine to trade | API cannot express a transaction; only bounded control commands |
| Compromised dashboard (XSS) | It can only call the API, which cannot sign; dangerous actions need typed confirmation; CSP, no `dangerouslySetInnerHTML` |
| Bug in the pipeline signs the wrong thing | Signer diffs the message against the approved plan and refuses anything beyond compute-budget + tip changes |
| Strategy code reaches the signer directly | Crate dependency rules make it a build failure (ADR-003) |
| Replay of an old control command | Commands carry ids and are idempotent; audited |

### 3.3 Hostile chain data

| Threat | Mitigation |
|---|---|
| Honeypot token (buy works, sell fails) | Safety verdict gate; post-buy sell simulation; mint blocklist on `TokenRestriction` |
| Transfer fee or hook silently eating proceeds | Token-2022 extensions parsed and applied to quotes ✅; unknown extension ⇒ `Unknown` ⇒ blocked |
| Fake pool account mimicking a real layout | Decode requires the correct owner program and a known layout version; pools are validated against the program that created them, not by shape alone |
| Malicious token name/metadata containing markup or scripts | Treated as untrusted text: escaped at render, never interpolated into HTML, truncated, and homoglyph-flagged in the UI |
| Adversarial account data crafted to crash the decoder | Decoders return errors, never panic; fuzzed in CI |
| Address lookup table resolving to unexpected accounts | ALT contents resolved and included in the signer's account-level checks; tip accounts never in an ALT ✅ |
| Pool state manipulated in the same slot we quote | On-chain slippage guard makes a stale quote fail rather than fill badly |

### 3.4 Provider and network

| Threat | Mitigation |
|---|---|
| Provider doctors or delays stream data | Cross-check: block meta from a second source, slot-lag monitoring, sanity bounds on quotes; a provider that disagrees with the chain is an alert |
| TLS interception | Pinned CA roots, TLS verification mandatory (`tonic` with native roots ✅), no plaintext transport anywhere |
| Provider credential leak | Credentials in the keystore/secrets file, rotated on suspicion, never in the repo |
| Block engine returns bogus bundle status | Bundle status is advisory; the authoritative outcome is the signature's fate on chain ([05-tx-lifecycle.md](05-tx-lifecycle.md) §1) |

### 3.5 Supply chain

| Threat | Mitigation |
|---|---|
| Malicious crate or npm package | Pinned versions and lockfiles committed; `cargo deny`/`cargo audit` and `npm audit` in CI; dependency additions reviewed deliberately |
| `build.rs` or `postinstall` exfiltration | Minimal dependency set in `signer`; builds run in CI, and the production host builds from a reviewed lockfile |
| Typosquatted package name | Every new dependency's repository is checked before it is added |
| Compromised upstream release | Versions are pinned; upgrades are deliberate, never automatic on the trading host |

### 3.6 Operational

| Threat | Mitigation |
|---|---|
| Two engines signing for one wallet | Postgres advisory lock; startup refuses without it |
| Accidental `live` mode | Requires config change *and* an explicit control command; default `off` |
| Fat-fingered limit change | Typed confirmation, config-defined maxima, full audit trail |
| Losing the ability to stop | Three independent kill switches, one of which is a local file ([07-risk.md](07-risk.md) §4) |
| Dev machine compromise | Never holds production keys; production keystore exists only on the server and in offline backup |
| Repo leaking secrets | Secrets never in the repo; `.gitignore` covers keystores and env files; a pre-commit secret scan |

---

## 4. Deliberately out of scope

- **Physical security** of the operator's machines.
- **Being outcompeted.** Losing a race is a business outcome, not a breach.
- **Chain-level attacks** (consensus, validator censorship) — we can only
  observe and stop.
- **Sandwich protection for others' transactions** — we do not sandwich
  (ADR-020); our own transactions may use `jitodontfront` ✅.

---

## 5. Residual risks, accepted knowingly

| Risk | Why accepted | Bound |
|---|---|---|
| Host compromise means key compromise | A remote signer/HSM costs latency; not worth it initially (ADR-014) | Treasury separation caps loss to loaded wallets |
| Single gRPC provider sees all our activity | Cost of redundancy | Trait allows a second provider later |
| Token safety checks cannot catch every trap | The attack surface grows faster than the checks | Position caps make any single trap survivable |
| Paper results may overstate live performance | Queue position and competition cannot be simulated | Canary phase at trivial size before scaling |

---

## 6. Incident response

1. **Stop**: engage the kill switch (file flag if the API is unreachable).
2. **Preserve**: snapshot the journal, database, and logs before restarting
   anything.
3. **Assess**: is this a bug, a bad market, or a compromise? Reconciliation
   drift and signer-policy rejections are the two signals that suggest
   compromise.
4. **If compromise is suspected**: treat every key on that host as lost —
   rotate wallets, move funds from the treasury side, revoke provider
   credentials and the API token.
5. **Then**: write the failure down, and add the test that would have caught
   it before restarting.
