use super::*;

/// TS `truthyEnvFlag` parsing (the env values that count as on).
#[test]
fn truthy_env_flag_follows_the_offline_convention() {
    for on in ["1", "true", "yes", "TRUE", "Yes"] {
        assert!(truthy_env_flag(Some(on)), "{on} is on");
    }
    for off in [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("no"),
        Some("off"),
    ] {
        assert!(!truthy_env_flag(off), "{off:?} is off");
    }
}

/// The env half of `is_request_timing_enabled` (serialized on the env
/// lock: the process env is global).
#[tokio::test]
async fn the_env_override_enables_request_timing() {
    let _guard = REQUEST_TIMING_ENV_LOCK.lock().await;
    let previous = std::env::var(REQUEST_TIMING_ENV).ok();
    std::env::remove_var(REQUEST_TIMING_ENV);
    assert!(!is_request_timing_enabled(false), "off without the flag");
    std::env::set_var(REQUEST_TIMING_ENV, "1");
    assert!(is_request_timing_enabled(false), "the env alone is on");
    assert!(is_request_timing_enabled(true), "either half is on");
    match previous {
        Some(value) => std::env::set_var(REQUEST_TIMING_ENV, value),
        None => std::env::remove_var(REQUEST_TIMING_ENV),
    }
}

/// The settings half: the `requestTiming` key (camelCase on the wire)
/// round-trips and the getter defaults to off.
#[test]
fn the_settings_flag_round_trips_and_defaults_off() {
    let settings: crate::settings::Settings =
        serde_json::from_str(r#"{"requestTiming": true}"#).unwrap();
    assert_eq!(settings.request_timing, Some(true));
    assert!(
        crate::settings::SettingsManager::in_memory(&settings).get_request_timing(),
        "the getter reads the merged flag"
    );
    assert!(
        !crate::settings::SettingsManager::in_memory(&crate::settings::Settings::default())
            .get_request_timing(),
        "unset means off"
    );
}
