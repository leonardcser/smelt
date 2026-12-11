use super::*;

#[test]
fn setting_write_updates_desired_state_before_live_effects() {
    let mut app = TestApp::builder().build();

    let succeeded = app
        .exec_lua_entry(
            r#"
                smelt.settings.show_slug = false
                assert(smelt.settings.show_slug == false)
                "#,
        )
        .is_ok();
    assert!(succeeded);
    assert!(app.lua_runtime_reconcile_pending());
    assert!(app.core_probe().config.settings.show_slug);
    assert!(!app.lua_probe().to_config().settings.show_slug);

    assert!(app.drain_idle_work());
    assert!(!app.core_probe().config.settings.show_slug);
}

#[test]
fn every_scalar_setting_write_reconciles_desired_state_and_live_effects() {
    use smelt_core::config::{SettingKind, SettingValue, SETTINGS};

    let mut app = TestApp::builder().build();
    app.set_prompt_placeholder_text("stale prediction".into());

    for declaration in SETTINGS {
        let current = (declaration.read)(&app.core_probe().config.settings);
        let next = match (declaration.key, declaration.kind, current) {
            (_, SettingKind::Bool, SettingValue::Bool(value)) => SettingValue::Bool(!value),
            ("compact_threshold", SettingKind::Number, _) => SettingValue::Number(0.65),
            ("compact_keep_recent_groups", SettingKind::Number, _) => SettingValue::Number(2.0),
            ("compact_ahead_tokens", SettingKind::Number, _) => SettingValue::Number(25000.0),
            (_, SettingKind::String, SettingValue::String(value)) => {
                let value = declaration
                    .choices
                    .and_then(|choices| choices.iter().find(|choice| **choice != value))
                    .map_or_else(
                        || format!("phase4_{}", declaration.key),
                        |value| value.to_string(),
                    );
                SettingValue::String(value)
            }
            _ => panic!("setting schema kind mismatch for {}", declaration.key),
        };
        let lua_value = match &next {
            SettingValue::Bool(value) => value.to_string(),
            SettingValue::Number(value) => value.to_string(),
            SettingValue::String(value) => serde_json::to_string(value).unwrap(),
        };
        assert!(
            app.run_lua(&format!(
                "smelt.settings[{}] = {lua_value}",
                serde_json::to_string(declaration.key).unwrap()
            )),
            "runtime write failed for {}",
            declaration.key
        );
        assert_eq!(
            app.core_probe().config.settings.get(declaration.key),
            Some(next.clone()),
            "resolved setting stayed stale for {}",
            declaration.key
        );
        assert_eq!(
            app.lua_probe().to_config().settings.get(declaration.key),
            Some(next),
            "desired setting stayed stale for {}",
            declaration.key
        );
    }

    assert!(app
        .ui_probe()
        .win(crate::app::PROMPT_WIN)
        .expect("prompt window")
        .vim_enabled());
    assert_eq!(
        app.placeholder_text(crate::app::PROMPT_WIN),
        None,
        "disabling prediction must clear existing ghost text"
    );
    assert_eq!(
        app.core_probe()
            .signals
            .get::<smelt_core::config::SettingValue>("settings_terminal_title"),
        Some(smelt_core::config::SettingValue::Bool(false))
    );
    assert!(!app.auto_reload_probe().start_pending);
    assert!(app.auto_reload_probe().handle.is_none());
    assert!(app.auto_reload_probe().events.is_none());
    assert!(app.auto_reload_probe().setup.is_none());
    assert!(app.run_lua("smelt.settings.auto_reload = true"));
    assert!(app.auto_reload_probe().start_pending);
    assert!(app.run_lua("smelt.settings.auto_reload = false"));
    assert!(!app.auto_reload_probe().start_pending);
    assert!(
        app.core_probe()
            .config
            .request_runtime_config()
            .cache_ttl_long
    );
}

#[test]
fn setting_write_reads_desired_value_while_preserving_startup_precedence() {
    let mut app = TestApp::builder().build();
    app.set_startup_setting_override_for_harness(
        "show_slug".into(),
        smelt_core::config::SettingValue::Bool(true),
    );
    let mut settings = app.core_probe().config.settings.clone();
    settings.show_slug = true;
    app.set_settings_for_harness(settings);

    assert!(app.run_lua(
        r#"
        smelt.settings.show_slug = false
        assert(smelt.settings.show_slug == false)
        local paired
        for key, value in pairs(smelt.settings) do
          if key == "show_slug" then paired = value end
        end
        assert(paired == false)
        "#,
    ));

    assert!(app.core_probe().config.settings.show_slug);
    assert!(!app.lua_probe().to_config().settings.show_slug);
}

#[test]
fn table_settings_are_owned_only_by_lua_state() {
    let mut app = TestApp::builder().build();
    let runtime_before = app.core_probe().config.clone();

    assert!(app.run_lua(
        r#"
        smelt.settings.notifications.turn_end = true
        smelt.settings.transcript.view.custom = "lua-owned"
        assert(smelt.settings.notifications.turn_end == true)
        assert(smelt.settings.transcript.view.custom == "lua-owned")
        "#,
    ));

    assert_eq!(app.core_probe().config, runtime_before);
}
