//! Guards the configs shipped in `configs/`.
//!
//! These files are the documented entry point for running the tools, so a typo
//! or a schema drift in one of them should fail here rather than in front of a
//! microscope.

/// Every config in `configs/` must both parse and pass `validate()`.
#[test]
fn shipped_configs_parse_and_validate() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("configs");
    let mut checked = Vec::new();

    for entry in std::fs::read_dir(&dir).expect("configs/ should exist") {
        let path = entry.expect("readable dir entry").path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }

        let cfg = rusty_tip::config::load_config(&path)
            .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
        cfg.validate()
            .unwrap_or_else(|e| panic!("{} failed to validate: {e}", path.display()));
        checked.push(path);
    }

    assert!(!checked.is_empty(), "no configs found in {}", dir.display());
}

/// A `[tip_prep.stability]` table may set only the fields it cares about; the
/// rest fall back to `StabilityConfig::default()`. Regression test for shipped
/// configs failing to load with a bare "missing field bias_range".
#[test]
fn partial_stability_table_falls_back_to_defaults() {
    let dir = std::env::temp_dir().join("rusty_tip_partial_stability_cfg");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("partial.toml");

    std::fs::write(
        &path,
        r#"
[nanonis]
host_ip = "127.0.0.1"
control_ports = [6501]

[data_acquisition]
data_port = 6590
sample_rate = 2000

[experiment_logging]
enabled = false
output_path = "./experiments"

[console]
verbosity = "info"

[tip_prep]
sharp_tip_bounds = [-2.0, 0.0]

[tip_prep.stability]
check_stability = false

[pulse_method]
type = "fixed"
voltage = 5.0
"#,
    )
    .expect("write temp config");

    let cfg = rusty_tip::config::load_config(&path).expect("a partial stability table should load");

    assert!(
        !cfg.tip_prep.stability.check_stability,
        "explicit value wins"
    );

    let defaults = rusty_tip::controller_types::StabilityConfig::default();
    assert_eq!(
        cfg.tip_prep.stability.bias_range, defaults.bias_range,
        "unspecified fields should come from Default"
    );
    assert_eq!(cfg.tip_prep.stability.bias_steps, defaults.bias_steps);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The shipped preset file parses, validates, and holds the two presets
/// the docs promise.
#[test]
fn shipped_presets_parse_and_validate() {
    use rusty_tip::controllers::{ControllerId, PresetStore, TomlPresetStore};

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(rusty_tip::config::DEFAULT_PRESETS_FILE);
    let store = TomlPresetStore::new(&path);
    let presets = store
        .list()
        .unwrap_or_else(|e| panic!("{} failed to load: {e}", path.display()));
    let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["tip-prep", "imaging-df"]);
    assert!(presets.iter().all(|p| p.id == ControllerId::Z));
    assert!(
        !presets[0].depends_on_operating_point(),
        "the tip-prep preset is a log current loop"
    );
    assert!(presets[1].depends_on_operating_point());
}

/// The config of the `o-tip` job names a limits file, which has to let its
/// deepest dip through: the job does not start otherwise.
#[test]
fn the_o_tip_config_and_its_limits_fit_together() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = rusty_tip::o_tip::OTipConfig::load(&root.join("configs/o_tip.toml")).unwrap();
    // It says what the defaults are, so that the two cannot drift apart,
    // and takes fingerprints on top, in a close-up long enough for them.
    let fingerprint = rusty_tip::fingerprint::FingerprintConfig::default();
    let defaults = rusty_tip::pickup::PickupConfig {
        close_up_height_m: 16.3e-9,
        fingerprint: Some(fingerprint.clone()),
        ..Default::default()
    };
    assert_eq!(config.pickup, defaults);
    config.pickup.validate().unwrap();
    // One band is enough for the dips and the fingerprint, also one that
    // runs through the scan a little askew.
    assert!(config.pickup.band_for_both_m() + 1e-9 < config.pickup.scan_size_m);
    let file = config.app.safety.limits_file.expect("a limits file");
    let limits = rusty_tip::limits::Limits::load(&root.join(file)).unwrap();
    assert!(limits.max_dip_m.unwrap() >= config.pickup.max_depth_m);
    assert!(limits.max_dip_m.unwrap() >= fingerprint.max_approach_m);
}

#[test]
fn a_misspelt_pickup_field_or_table_is_an_error() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let good = std::fs::read_to_string(root.join("configs/o_tip.toml")).unwrap();
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("misspelt_o_tip.toml");
    for (right, wrong, named) in [
        ("max_depth_m", "max_dept_m", "max_dept_m"),
        ("[pickup]", "[pikcup]", "pickup"),
        ("[o_tip]", "[otip]", "o_tip"),
    ] {
        std::fs::write(&path, good.replace(right, wrong)).unwrap();
        let err = rusty_tip::o_tip::OTipConfig::load(&path).unwrap_err();
        assert!(err.to_string().contains(named), "{err}");
    }
}
