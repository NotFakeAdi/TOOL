//! Preflight and startup refusals, on the shipped example configuration.
//!
//! What must hold: funded mainnet cannot be configured into this build;
//! missing provider credentials, directories, keystores and disk stop
//! startup; and no check ever prints a secret.

use std::path::{Path, PathBuf};

use tool_engine::gate::MAINNET_GENESIS;
use tool_engine::preflight::{self, Level};
use tool_engine::run;

const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";

fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("tool-preflight-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// The example configuration with its data directory moved to `data` and
/// its Yellowstone token variable pointed at one that is always set (PATH),
/// then `edit` applied to the text.
fn example(data: &Path, edit: impl Fn(String) -> String) -> tool_config::Config {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/config/engine.example.toml"),
    )
    .unwrap()
    .replace(
        "data_dir = \"/var/lib/tool\"",
        &format!("data_dir = \"{}\"", data.display()),
    )
    .replace(
        "x_token_env = \"YELLOWSTONE_X_TOKEN\"",
        "x_token_env = \"PATH\"",
    );
    tool_config::Config::load_str(&edit(text)).expect("valid configuration")
}

fn failures(checks: &[preflight::Check]) -> Vec<String> {
    checks
        .iter()
        .filter(|c| c.level == Level::Fail)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect()
}

#[test]
fn the_shipped_example_passes_every_local_check() {
    let data = temp("example");
    let checks = preflight::startup(&example(&data, |t| t), false);
    assert!(
        failures(&checks).is_empty(),
        "{}",
        preflight::render(&checks)
    );
    let text = preflight::render(&checks);
    assert!(text.contains("funded mainnet execution impossible in this build"));
    assert!(text.contains("source.x_token_env: environment variable PATH (set)"));
}

#[test]
fn the_example_switched_to_mainnet_runs_paper_but_refuses_live() {
    let data = temp("mainnet");
    let mainnet = |t: String| t.replace(DEVNET_GENESIS, MAINNET_GENESIS);
    // Paper and simulate on mainnet: the 7-day paper run.
    let paper = preflight::startup(&example(&data, mainnet), false);
    assert!(failures(&paper).is_empty(), "{}", preflight::render(&paper));

    // Live acknowledged: refused by preflight and by startup, before any
    // network call or key.
    let acknowledged = example(&data, |t| {
        mainnet(t).replace("allow_live_trading = false", "allow_live_trading = true")
    });
    let checks = preflight::startup(&acknowledged, false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.starts_with("live-safety") && f.contains("cannot execute")),
        "{}",
        preflight::render(&checks)
    );
    let started = run::start(&acknowledged, false);
    let Err(e) = started else {
        panic!("a live mainnet configuration started")
    };
    assert!(e.to_string().contains("live-safety"), "{e}");

    // A live strategy as well: both refusals.
    let live = example(&data, |t| {
        mainnet(t)
            .replace("allow_live_trading = false", "allow_live_trading = true")
            .replace("max_mode = \"paper\"", "max_mode = \"live\"")
            .replace("mode = \"paper\"\nwallets", "mode = \"live\"\nwallets")
    });
    let checks = preflight::startup(&live, false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.contains("are live on mainnet")),
        "{}",
        preflight::render(&checks)
    );
}

#[test]
fn provider_credentials_must_come_from_the_environment_and_are_never_printed() {
    let data = temp("providers");
    let keyed = example(&data, |t| {
        t.replace(
            "rpc_url = \"https://api.devnet.solana.com\"",
            "rpc_url = \"https://rpc.example/?api-key=SECRET-KEY-1\"",
        )
    });
    let checks = preflight::startup(&keyed, false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.contains("cluster.rpc_url is a literal URL")),
        "{}",
        preflight::render(&checks)
    );
    assert!(!preflight::render(&checks).contains("SECRET"));

    let unset = example(&data, |t| {
        t.replace(
            "x_token_env = \"PATH\"",
            "x_token_env = \"TOOL_TEST_UNSET_TOKEN_7C1D\"",
        )
    });
    let checks = preflight::startup(&unset, false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.contains("TOOL_TEST_UNSET_TOKEN_7C1D is not set")),
        "{}",
        preflight::render(&checks)
    );
    let Err(e) = run::start(&unset, false) else {
        panic!("started without its stream token")
    };
    assert!(e.to_string().contains("TOOL_TEST_UNSET_TOKEN_7C1D"), "{e}");
}

#[test]
fn missing_directories_keystores_and_disk_are_refused() {
    let data = temp("dirs");
    let missing = data.join("not-created");
    let checks = preflight::run(&example(&missing, |t| t), false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.contains("does not exist")),
        "{}",
        preflight::render(&checks)
    );

    let full = example(&data, |t| {
        t.replace(
            "typical_priority_fee = 10_000",
            "typical_priority_fee = 10_000\nmin_free_disk_bytes = 18_000_000_000_000_000_000",
        )
    });
    let checks = preflight::startup(&full, false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.starts_with("disk") && f.contains("below the floor")),
        "{}",
        preflight::render(&checks)
    );
    assert!(
        run::start(&full, true).is_err(),
        "startup refuses a full disk"
    );

    // A signing wallet's keystore must exist and be owner-only.
    let store = data.join("tool.keystore");
    let signing = |t: String| {
        t.replace("allow_live_trading = false", "allow_live_trading = true")
            .replace("max_mode = \"paper\"", "max_mode = \"live\"")
            .replace("mode = \"paper\"\nwallets", "mode = \"live\"\nwallets")
            .replace(
                "/var/lib/tool/keystore/tool.keystore",
                &store.display().to_string(),
            )
            .replace(
                "keystore_passphrase_env = \"TOOL_KEYSTORE_PASSPHRASE\"",
                "keystore_passphrase_env = \"PATH\"",
            )
    };
    let checks = preflight::startup(&example(&data, signing), false);
    assert!(
        failures(&checks)
            .iter()
            .any(|f| f.contains("keystore") && f.contains("does not exist")),
        "{}",
        preflight::render(&checks)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&store, b"sealed").unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o644)).unwrap();
        let checks = preflight::startup(&example(&data, signing), false);
        assert!(
            failures(&checks).iter().any(|f| f.contains("mode 644")),
            "{}",
            preflight::render(&checks)
        );
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600)).unwrap();
        let checks = preflight::startup(&example(&data, signing), false);
        assert!(
            failures(&checks).is_empty(),
            "{}",
            preflight::render(&checks)
        );
    }
}

#[test]
fn an_offline_run_refuses_anything_above_paper() {
    let data = temp("offline");
    let simulate = example(&data, |t| {
        t.replace("mode = \"paper\"\nwallets", "mode = \"simulate\"\nwallets")
    });
    let Err(e) = run::start(&simulate, true) else {
        panic!("an offline run started a simulate strategy")
    };
    assert!(e.to_string().contains("paper strategies only"), "{e}");
}
