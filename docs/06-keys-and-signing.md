# Wallet, signing and key management

Hard rule: **no plaintext private key ever exists in the dashboard, API,
logs, database, strategy code, environment variables, error messages, crash
dumps or metrics.** Everything below exists to make that mechanically true
rather than a matter of discipline.

---

## 1. Where keys live

```
keystore file (encrypted, 0600)
        │  passphrase supplied at engine start (prompt, or an operator-provided
        │  secret file that is read once and unlinked from memory after use)
        ▼
engine process memory  ──►  Zeroizing<SigningKey>, no Debug/Display/Serialize
        │
        ▼
signer crate  ──► sign(message, approved_plan) ──► Signature
```

- Keys are **only** in the `engine` process. `ledger`, `intel`, `api` and the
  dashboard have no code path that can obtain one (ADR-003 dependency rules).
- The keystore holds each key encrypted individually, so one key's compromise
  is not all keys.
- The database stores a **key reference** (`keystore_id`, label, role, public
  key). Never a secret.
- Config files store a keystore path and key ids. The config struct's `Debug`
  implementation redacts the passphrase field.

### 1.1 Type-level protection

```rust
pub struct SigningKey(Zeroizing<[u8; 64]>);   // no derive(Debug), no Serialize
impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("SigningKey(redacted)") }
}
```

A `SigningKey` cannot be formatted, serialized, cloned into a log line, or
sent over the bus, because the types do not permit it. This is checked by a
test that asserts the absence of those impls, plus a CI grep for
`unsafe`/transmute in the signer crate.

---

## 2. Wallet model

| Role | Purpose | Constraints |
|---|---|---|
| `trading` | Executes strategy trades | Per-wallet caps; assigned to specific strategies |
| `fee_payer` | Optional separate fee payer | Holds only SOL; never holds positions |
| `treasury` | Holds the bulk of funds | **Not loaded by the engine in normal operation**; used for manual top-ups |

**Treasury separation is the main structural protection.** The engine can only
lose what its loaded trading wallets hold. Topping up is a deliberate
operator action, which makes the maximum automated loss a number you choose in
advance rather than the size of the whole account.

**Wallet exclusivity.** One engine instance owns a wallet, enforced by a
Postgres advisory lock held for the process lifetime
([ARCHITECTURE.md](ARCHITECTURE.md) §3). Two engines cannot sign for the same
wallet, so nonce/balance races between processes cannot occur.

---

## 3. Signing policy (enforced inside the signer, independent of risk)

Every signature request is checked against:

| Check | Rejects |
|---|---|
| Journal entry exists for this `attempt_id` | Any signature not recorded first (ADR-007) |
| Message diff vs approved plan | Any instruction change beyond compute-budget instructions and the tip transfer |
| Program allowlist | Instructions targeting programs we never intend to call |
| Outflow cap | Simulated/calculated SOL or token outflow above the per-transaction cap |
| Tip cap | A tip above the configured maximum |
| Account allowlist for transfers | A system transfer to an address that is not a known tip account or a configured destination |
| Signer set | A message requiring signatures from wallets not assigned to this strategy |
| Rate limit | More than N signatures per wallet per window |
| Kill switch | Any signature while engaged |

**Why duplicate the risk engine here.** The risk engine decides *should we*;
the signer decides *is this the thing that was approved*. A bug in the
pipeline between approval and signing — a wrong account, a swapped mint, a
mutated amount — is caught by the diff check, which is the single most
valuable control in this document.

### 3.1 Rejections are loud

A policy rejection is an alert, not a debug log. Policy should never fire in
normal operation; if it does, something upstream is wrong and trading for
that wallet pauses pending a look.

---

## 4. Key lifecycle

| Stage | Rule |
|---|---|
| Generation | Generated offline or by a local CLI; the engine never generates a key it then uses automatically |
| Storage | Encrypted keystore, file permissions restricted, backed up encrypted and offline |
| Loading | At startup only; a running engine cannot be told to load a new key over the network |
| Rotation | New wallet, funds moved by an operator, old wallet retired to zero; rotation is routine after any suspicion |
| Retirement | Key removed from the keystore; public key retained in the database for historical ledger entries |
| Compromise | Kill switch, halt, move funds from the treasury side, rotate every key that shared the host |

**Backups.** The keystore backup lives outside the repo, outside OneDrive, and
outside the server. A keystore in a synced folder is a keystore on someone
else's computer.

---

## 5. What the API and dashboard can and cannot do

| Action | Allowed? |
|---|---|
| View public keys, balances, positions | Yes |
| Pause a strategy, engage the kill switch, lower limits | Yes (audited) |
| Raise limits, enable `live` mode | Yes, but only within config-defined maxima, and audited |
| Request a flatten (close positions) | Yes — it becomes an *intent* that runs the full pipeline |
| Submit a raw transaction, or specify instructions | **No such endpoint exists** |
| Read or export any key | **No such endpoint exists** |
| Trigger a keystore unlock | No — unlock is local to engine startup |

The API's most dangerous capability is therefore "make the system trade less",
which is the correct direction for a remote surface to be able to push.

---

## 6. Remote and hardware signers (later)

The `Signer` trait accommodates a remote signer or HSM without changing the
pipeline. It is not used initially because it adds a network round trip per
signature (ADR-014). It becomes attractive for treasury operations, where
latency is irrelevant and physical confirmation is a real gain.

---

## 7. Verification

These are tests, not intentions:

1. No `Debug`/`Serialize`/`Display` impl exists for key types (compile-time
   assertion test).
2. A log-scraping test runs the engine through a full paper trade with
   `TRACE` logging and asserts the key bytes appear nowhere in output.
3. A test asserts the `api` and `ledger` crates have no dependency path to
   `signer` (the `cargo metadata` check).
4. A signer test feeds a message that differs from the approved plan by one
   account and asserts rejection.
5. A test asserts a keystore file with permissive permissions is refused at
   startup.
