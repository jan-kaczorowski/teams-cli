use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

#[test]
fn new_conversation_commands_declare_their_confirmation_and_bounded_search_contracts() {
    for name in ["people search", "chats create"] {
        let output = Command::cargo_bin("teams")
            .unwrap()
            .args(["schema", "--command", name])
            .output()
            .unwrap();
        assert!(output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let command = &value["commands"][0];
        assert_eq!(command["name"], name);
        if name == "people search" {
            assert_eq!(command["effects"], "read_only");
            assert_eq!(command["cardinality"], "bounded");
        } else {
            assert_eq!(command["confirmation_bypass_arg"], "--yes");
        }
    }
}

#[test]
fn message_search_declares_literal_bounded_offset_paging() {
    let output = Command::cargo_bin("teams")
        .unwrap()
        .args(["schema", "--command", "messages search"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let command = &value["commands"][0];
    assert_eq!(command["effects"], "read_only");
    assert_eq!(command["pagination"]["style"], "offset");
    assert_eq!(command["args"][0]["name"], "query");
    assert_eq!(command["args"][1]["x-maximum"], 25);
    assert!(
        command["envelope_fields"]["partial"]["reason"]
            .as_str()
            .unwrap()
            .contains("desktop_scan_limit")
    );
    assert_eq!(
        command["extensions"]["backends"],
        serde_json::json!(["graph", "desktop"])
    );
}

#[test]
fn message_search_rejects_invalid_input_before_loading_a_profile() {
    let temp = tempfile::tempdir().unwrap();
    for query in ["", "  ", "bad\nquery", &"x".repeat(257)] {
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .args(["messages", "search", query])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("message search must contain"));
    }
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["messages", "search", "release", "--limit", "26"])
        .assert()
        .code(2);
}

#[test]
fn create_chat_blocks_read_only_and_requires_confirmation_before_connecting() {
    for backend in ["graph", "desktop"] {
        let temp = tempfile::tempdir().unwrap();
        let mut init = Command::cargo_bin("teams").unwrap();
        init.env("XDG_CONFIG_HOME", temp.path())
            .args(["init", "--backend", backend, "--no-login", "--read-only"])
            .assert()
            .success();
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .args(["chats", "create", "--recipient", "PERSON_ID", "--yes"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("\"kind\":\"read_only\""));
        let mut writable = Command::cargo_bin("teams").unwrap();
        writable.env("XDG_CONFIG_HOME", temp.path()).args([
            "init",
            "--backend",
            backend,
            "--no-login",
        ]);
        if backend == "desktop" {
            writable.arg("--allow-send");
        }
        writable.assert().success();
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .args(["chats", "create", "--recipient", "PERSON_ID"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "\"kind\":\"confirmation_required\"",
            ));
    }
}

#[test]
fn recipient_search_rejects_short_and_control_queries_before_loading_a_profile() {
    let temp = tempfile::tempdir().unwrap();
    for query in ["a", "Alex\nInjected"] {
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .args(["people", "search", query])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "recipient search must contain 2–256 characters",
            ));
    }
}

#[test]
fn capabilities_scope_personal_accounts_to_the_desktop_backend() {
    for command in ["capabilities", "schema"] {
        let output = Command::cargo_bin("teams")
            .unwrap()
            .args(["--json", command])
            .output()
            .unwrap();
        assert!(output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let backends = if command == "schema" {
            &value["extensions"]["backends"]
        } else {
            &value["backends"]
        };
        assert_eq!(
            backends["desktop"]["account_types"],
            serde_json::json!([
                "Microsoft 365 work or school",
                "personal Microsoft accounts"
            ])
        );
        assert_eq!(
            backends["desktop"]["account_selection"],
            "account_type_then_single_account_only"
        );
        assert_eq!(
            backends["graph"]["account_types"],
            serde_json::json!(["Microsoft 365 work or school"])
        );
    }
}

#[test]
fn schema_is_offline_and_clispec_v03_shaped() {
    let output = Command::cargo_bin("teams")
        .unwrap()
        .arg("schema")
        .output()
        .unwrap();
    assert!(output.status.success());
    let schema: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(schema["clispec"], "0.3");
    assert_eq!(schema["name"], "teams");

    let commands = schema["commands"].as_array().unwrap();
    assert!(!commands.is_empty());
    for command in commands {
        assert!(command["name"].as_str().is_some());
        assert!(command["description"].as_str().is_some());
        assert!(matches!(
            command["effects"].as_str(),
            Some("read_only" | "idempotent" | "non_idempotent")
        ));
        if command
            .get("output_kind")
            .and_then(Value::as_str)
            .unwrap_or("data")
            == "data"
        {
            assert!(command["cardinality"].as_str().is_some());
            assert!(
                command.get("output_fields").is_some() || command.get("stdout_schema").is_some()
            );
        }
        if command["cardinality"] == "unbounded" {
            let names: Vec<&str> = command["args"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|arg| arg["name"].as_str())
                .collect();
            match command["pagination"]["style"].as_str().unwrap() {
                "cursor" => {
                    assert!(names.contains(&command["pagination"]["cursor_arg"].as_str().unwrap()))
                }
                "offset" => {
                    assert!(names.contains(&command["pagination"]["offset_arg"].as_str().unwrap()))
                }
                style => panic!("unexpected pagination style: {style}"),
            }
            assert!(names.contains(&command["pagination"]["limit_arg"].as_str().unwrap()));
            assert!(names.contains(&command["fields_arg"].as_str().unwrap()));
        }
    }
    assert!(
        schema["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| error["kind"] == "tty_required")
    );
}

#[test]
fn schema_validates_against_the_official_clispec_v03_schema() {
    let official: Value = serde_json::from_str(include_str!("fixtures/clispec-v0.3.json")).unwrap();
    let validator = jsonschema::validator_for(&official).unwrap();
    let schema = |args: &[&str]| -> Value {
        let output = Command::cargo_bin("teams")
            .unwrap()
            .arg("schema")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let full = schema(&[]);
    if let Err(error) = validator.validate(&full) {
        panic!("{error} at {}", error.instance_path());
    }
    let kinds: Vec<&str> = full["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    let globals: Vec<&str> = full["global_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    for command in full["commands"].as_array().unwrap() {
        let name = command["name"].as_str().unwrap();
        assert!(validator.is_valid(&schema(&["--command", name])), "{name}");
        for kind in command["errors"].as_array().unwrap() {
            assert!(kinds.contains(&kind.as_str().unwrap()), "{name}: {kind}");
        }
        if let Some(bypass) = command["confirmation_bypass_arg"].as_str() {
            assert!(globals.contains(&bypass), "{name}");
        }
        let example = command["example"]["args"].as_array().unwrap();
        let words: Vec<&str> = example.iter().map(|a| a.as_str().unwrap()).collect();
        assert_eq!(words[..name.split(' ').count()].join(" "), name);
    }
}

#[test]
fn reply_to_is_limited_to_chat_messages() {
    for args in [
        vec![
            "messages",
            "send",
            "--team",
            "team",
            "--channel",
            "channel",
            "--reply-to",
            "1",
            "--body",
            "hi",
        ],
        vec!["messages", "send", "--reply-to", "1", "--body", "hi"],
    ] {
        let output = Command::cargo_bin("teams")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.status.code(), Some(2));
    }
    let output = Command::cargo_bin("teams")
        .unwrap()
        .args(["schema", "--command", "messages send"])
        .output()
        .unwrap();
    let schema: Value = serde_json::from_slice(&output.stdout).unwrap();
    let args = schema["commands"][0]["args"].as_array().unwrap();
    assert!(args.iter().any(|arg| arg["name"] == "--reply-to"));
}

#[test]
fn schema_can_select_one_command() {
    Command::cargo_bin("teams")
        .unwrap()
        .args(["schema", "--command", "messages send"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("\"name\": \"messages send\"")
                .and(predicate::str::contains("channels list").not()),
        );
}

#[test]
fn demo_snapshot_is_deterministic_and_ansi_free() {
    Command::cargo_bin("teams")
        .unwrap()
        .args([
            "tui",
            "--demo",
            "--snapshot",
            "--width",
            "90",
            "--height",
            "26",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Launch room"))
        .stdout(predicate::str::contains("release candidate is green"))
        .stdout(predicate::str::contains("\u{1b}[").not());
}

#[test]
fn no_args_never_prompts_when_piped() {
    Command::cargo_bin("teams")
        .unwrap()
        .assert()
        .code(2)
        .stderr(predicate::str::contains("\"kind\":\"tty_required\""));
}

#[test]
fn noninteractive_init_uses_the_maintained_client_id() {
    let temp = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["init", "--no-login"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["client_id"], "66ebad71-1604-48fc-a086-0d4caa24988b");
    assert_eq!(result["tenant"], "organizations");
    assert_eq!(result["channel_history_requested"], false);
    assert_eq!(result["read_only"], false);
    assert!(temp.path().join("teams/config.toml").is_file());
}

#[test]
fn browser_auto_start_is_opt_in_and_does_not_affect_offline_or_scripted_commands() {
    let temp = tempfile::tempdir().unwrap();
    let missing_browser = temp.path().join("missing-browser");
    let browser_data = temp.path().join("browser-data");
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args([
            "init",
            "--backend",
            "desktop",
            "--desktop-client",
            "browser",
            "--desktop-account",
            "work-school",
            "--auto-start",
            "--no-login",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"browser_auto_start\": true"));
    // A nonexistent executable would fail if any of these paths attempted startup.
    for command in [
        vec!["config", "show"],
        vec!["auth", "status", "--offline"],
        vec!["tui", "--demo", "--snapshot"],
    ] {
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .env("TEAMS_DESKTOP_BROWSER", &missing_browser)
            .env("TEAMS_DESKTOP_BROWSER_DATA_DIR", &browser_data)
            .args(command)
            .assert()
            .success();
    }
    let diagnosis = Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .env("TEAMS_DESKTOP_BROWSER", &missing_browser)
        .env("TEAMS_DESKTOP_BROWSER_DATA_DIR", &browser_data)
        .args(["doctor", "--offline"])
        .output()
        .unwrap();
    assert!(!diagnosis.status.success());
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        let value: Value = serde_json::from_slice(&diagnosis.stdout).unwrap();
        assert_eq!(value["offline"], true);
        assert_eq!(value["connection"], Value::Null);
        assert_eq!(value["healthy"], false);
    } else {
        let value: Value = serde_json::from_slice(&diagnosis.stderr).unwrap();
        assert_eq!(value["error"]["kind"], "unsupported");
    }
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .env("TEAMS_DESKTOP_BROWSER", &missing_browser)
        .env("TEAMS_DESKTOP_BROWSER_DATA_DIR", &browser_data)
        .args(["chats", "list", "--limit", "1"])
        .assert()
        .failure()
        .stderr(if cfg!(any(target_os = "macos", target_os = "linux")) {
            predicate::str::contains("no session access was attempted")
        } else {
            predicate::str::contains("unsupported")
        });
    assert!(
        !browser_data.exists(),
        "reads must not prepare a browser session"
    );
    for flags in [
        vec!["--auto-start", "--no-login"],
        vec!["--backend", "desktop", "--auto-start", "--no-login"],
    ] {
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .arg("init")
            .args(flags)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "--auto-start requires a desktop browser profile",
            ));
    }
}

#[test]
fn init_can_create_a_read_only_profile_and_config_show_resolves_it() {
    let temp = tempfile::tempdir().unwrap();
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["init", "--no-login", "--read-only"])
        .assert()
        .success();

    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["config", "show"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"read_only\": true"));
}

#[test]
fn profile_lifecycle_and_offline_auth_status_are_local() {
    let temp = tempfile::tempdir().unwrap();
    // Credentials use profile names independently of config folders.
    let work = format!("profile-work-{:032x}", rand::random::<u128>());
    let sandbox = format!("profile-sandbox-{:032x}", rand::random::<u128>());
    for (name, backend) in [(&work, "graph"), (&sandbox, "desktop")] {
        Command::cargo_bin("teams")
            .unwrap()
            .env("XDG_CONFIG_HOME", temp.path())
            .args([
                "--profile",
                name,
                "init",
                "--backend",
                backend,
                "--no-login",
            ])
            .assert()
            .success();
    }

    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["profile", "use", &work])
        .assert()
        .success();

    let list = Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["--output", "json", "profile", "list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let value: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(value["total"], 2);
    assert!(
        value["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|profile| { profile["name"] == work && profile["active"] == true })
    );

    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["auth", "status", "--offline"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"verified\": false"));

    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .args(["profile", "remove", &sandbox, "--yes"])
        .assert()
        .success();
}

#[test]
fn suite_exit_codes_and_error_kinds_are_stable() {
    let schema: Value = serde_json::from_slice(
        &Command::cargo_bin("teams")
            .unwrap()
            .arg("schema")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let errors = schema["errors"].as_array().unwrap();
    let code = |kind: &str| {
        errors.iter().find(|error| error["kind"] == kind).unwrap()["exit_code"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(code("invalid_input"), 2);
    assert_eq!(code("auth"), 3);
    assert_eq!(code("not_found"), 4);
    assert_eq!(code("api_error"), 5);
    assert_eq!(code("rate_limit"), 6);
    assert_eq!(code("read_only"), 2);
    assert_eq!(code("unhealthy"), 7);
    assert_eq!(code("unconfirmed"), 8);
    assert_eq!(code("confirmation_required"), 2);
}

#[test]
fn doctor_reports_failing_checks_and_exits_unhealthy() {
    let temp = tempfile::tempdir().unwrap();
    // The keyring is keyed by profile, independently of XDG_CONFIG_HOME.
    let profile = format!("doctor-fixture-{:032x}", rand::random::<u128>());
    let teams = || {
        let mut command = Command::cargo_bin("teams").unwrap();
        command
            .env("XDG_CONFIG_HOME", temp.path())
            .args(["--profile", &profile]);
        for variable in [
            "TEAMS_PROFILE",
            "TEAMS_ACCESS_TOKEN",
            "TEAMS_CLIENT_ID",
            "TEAMS_TENANT",
            "TEAMS_READ_ONLY",
        ] {
            command.env_remove(variable);
        }
        command
    };
    teams().args(["init", "--no-login"]).assert().success();

    let output = teams().args(["doctor", "--offline"]).output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["healthy"], false);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("\"kind\":\"unhealthy\""));
    assert!(stderr.contains("credential_store"));
    let credential_check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "credential_store")
        .unwrap();
    assert_eq!(credential_check["status"], "fail");
    let credential_detail = credential_check["detail"].as_str().unwrap();
    // Headless Linux may have no Secret Service. Keep that helper failure
    // distinct from a usable store with no credential on macOS/Windows.
    assert!(
        credential_detail == "run `teams auth login`"
            || credential_detail.starts_with("Could not read the saved credential:")
    );

    teams()
        .args(["--output", "text", "doctor", "--offline"])
        .assert()
        .code(7)
        .stdout(predicate::str::contains(
            "channel_history    optional  optional;",
        ))
        .stdout(predicate::str::contains(format!(
            "credential_store   fail      {credential_detail}"
        )))
        .stderr(predicate::str::contains("Hint:").not());
}

#[test]
fn headless_browser_login_refuses_before_writing_config() {
    let temp = tempfile::tempdir().unwrap();
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .arg("init")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "browser sign-in requires a terminal",
        ));
    assert!(!temp.path().join("teams/config.toml").exists());
}

#[test]
fn schema_declares_default_app_and_privileged_scope() {
    let output = Command::cargo_bin("teams")
        .unwrap()
        .arg("schema")
        .output()
        .unwrap();
    assert!(output.status.success());
    let schema: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        schema["extensions"]["default_client_id"],
        "66ebad71-1604-48fc-a086-0d4caa24988b"
    );
    assert!(
        schema["extensions"]["baseline_scopes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|scope| scope != "ChannelMessage.Read.All")
    );
    assert_eq!(
        schema["extensions"]["privileged_scopes"],
        serde_json::json!(["ChannelMessage.Read.All"])
    );
}

#[test]
fn recordings_say_how_to_download_a_transcript_with_speaker_names() {
    let hint = predicate::str::contains("sharepoint files download")
        .and(predicate::str::contains("--format json"));
    let help = Command::cargo_bin("teams")
        .unwrap()
        .args(["messages", "recordings", "--help"])
        .assert()
        .success();
    // Help wraps to the terminal; compare with single spaces.
    let help = String::from_utf8(help.get_output().stdout.clone()).unwrap();
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(hint.eval(&help), "{help}");

    let schema = Command::cargo_bin("teams")
        .unwrap()
        .args(["schema", "--command", "messages recordings"])
        .assert()
        .success();
    let schema: Value = serde_json::from_slice(&schema.get_output().stdout).unwrap();
    let field = schema["commands"][0]["output_fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["name"] == "transcript_url")
        .expect("transcript_url output field");
    assert!(hint.eval(field["description"].as_str().unwrap()), "{field}");
}

#[test]
fn recordings_bound_how_far_back_one_call_reads() {
    let schema = Command::cargo_bin("teams")
        .unwrap()
        .args(["schema", "--command", "messages recordings"])
        .assert()
        .success();
    let schema: Value = serde_json::from_slice(&schema.get_output().stdout).unwrap();
    let command = &schema["commands"][0];
    let arg = |name: &str| {
        command["args"]
            .as_array()
            .unwrap()
            .iter()
            .find(|arg| arg["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not in the schema"))
    };
    assert_eq!(arg("--pages")["default"], 1);
    assert_eq!(arg("--pages")["x-maximum"], 20);
    assert_eq!(arg("--stop-after")["x-minimum"], 1);
    assert!(command["envelope_fields"]["skipped"]["unreadable"].is_string());
    assert!(command["envelope_fields"]["pages_read"].is_string());

    // Out-of-range values are refused while parsing, before any profile is read.
    for refused in [["--pages", "0"], ["--pages", "21"], ["--stop-after", "0"]] {
        Command::cargo_bin("teams")
            .unwrap()
            .args(["messages", "recordings", "--chat", "19:x"])
            .args(refused)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(refused[0]));
    }
}

#[test]
fn recordings_refuse_an_empty_field_list_before_reading_anything() {
    // No profile exists here, so reaching a backend would fail with another error.
    let temp = tempfile::tempdir().unwrap();
    Command::cargo_bin("teams")
        .unwrap()
        .env("XDG_CONFIG_HOME", temp.path())
        .env_remove("TEAMS_PROFILE")
        .env_remove("TEAMS_ACCESS_TOKEN")
        .args(["messages", "recordings", "--chat", "19:x", "--fields", ","])
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "--fields must name at least one field",
        ));
}
