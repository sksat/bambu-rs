//! Black-box CLI tests (device-independent parts): help, config management,
//! and exit codes. The `status` command needs a real printer and is covered by
//! the manual e2e flow, not here.
//!
//! Gated on the `cli` feature: these drive the `bambu` binary, which isn't built
//! without `cli`, so a lib-only build must not try to run them.
#![cfg(feature = "cli")]

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};

fn tmp_cfg(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bambu-cli-it-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A `bambu` command with an isolated config dir and no `BAMBU_*` env leaking in.
/// Runs in the (empty) config dir as CWD so a developer's `.env` in the repo
/// root can't bleed into these hermetic tests.
fn bambu(cfg: &Path) -> Command {
    let mut c = Command::cargo_bin("bambu").unwrap();
    c.current_dir(cfg)
        .env("XDG_CONFIG_HOME", cfg)
        .env_remove("BAMBU_IP")
        .env_remove("BAMBU_SERIAL")
        .env_remove("BAMBU_ACCESS_CODE")
        .env_remove("BAMBU_MODEL");
    c
}

#[test]
fn help_succeeds() {
    let cfg = tmp_cfg("help");
    bambu(&cfg)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Bambu Lab"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn status_without_config_or_env_is_validation_error() {
    let cfg = tmp_cfg("status-noconf");
    bambu(&cfg).arg("status").assert().code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn unknown_explicit_printer_errors_instead_of_falling_back_to_env() {
    // A --printer typo must NOT silently run against a BAMBU_*-supplied target.
    let cfg = tmp_cfg("bad-printer");
    Command::cargo_bin("bambu")
        .unwrap()
        .current_dir(&cfg)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("BAMBU_IP", "203.0.113.4")
        .env("BAMBU_SERIAL", "S")
        .env("BAMBU_ACCESS_CODE", "C")
        .env("BAMBU_MODEL", "a1mini")
        .args(["--printer", "nope", "status"])
        .assert()
        .code(3); // UnknownProfile, before any connection attempt
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn job_start_dry_run_shows_payload_without_a_target() {
    let cfg = tmp_cfg("job-dry");
    // dry-run builds the payload only — no config/connection needed.
    bambu(&cfg)
        .args(["job", "start", "/cache/x.gcode.3mf", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("project_file"))
        .stdout(predicate::str::contains("Metadata/plate_1.gcode"));
    bambu(&cfg)
        .args(["job", "start", "/cache/x.gcode", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("gcode_file"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn calibrate_flags_dry_run_and_confirm_gate() {
    let cfg = tmp_cfg("calibrate");
    // A specific routine flag; dry run is human-readable (stderr) by default.
    bambu(&cfg)
        .args(["calibrate", "--bed-level", "--dry-run"])
        .assert()
        .success()
        .stderr(predicate::str::contains("bed level"))
        .stderr(predicate::str::contains("vibration").not());
    // No routine flag → defaults to ALL routines (mirrors the dashboard picker).
    bambu(&cfg)
        .args(["calibrate", "--dry-run", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"bed_level\": true"))
        .stdout(predicate::str::contains("\"vibration\": true"))
        .stdout(predicate::str::contains("\"motor_noise\": true"));
    // Not a dry run and no --confirm → refused before any I/O (exit 4).
    bambu(&cfg)
        .args(["calibrate", "--vibration"])
        .assert()
        .code(4); // CONFIRM_REQUIRED
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn expect_guards_reject_raw_gcode_offline() {
    // --expect-md5/--expect-plate are .3mf-only; on a raw .gcode they fail fast
    // (exit 3) before any network I/O, so this needs no printer.
    let cfg = tmp_cfg("expect-gcode");
    bambu(&cfg)
        .args(["job", "start", "/cache/x.gcode", "--expect-plate", "1"])
        .assert()
        .code(3);
    bambu(&cfg)
        .args(["job", "start", "/cache/x.gcode", "--expect-md5", "deadbeef"])
        .assert()
        .code(3);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn ams_map_out_of_range_fails_fast_offline() {
    // Tray range is checked before any network I/O, so a bad --ams-map exits 3
    // even with no printer. (Length-vs-filament-count needs the 3mf, so it isn't
    // checked here.)
    let cfg = tmp_cfg("ams-range");
    bambu(&cfg)
        .args([
            "job",
            "start",
            "/cache/x.gcode.3mf",
            "--ams-map",
            "0,9",
            "--dry-run",
        ])
        .assert()
        .code(3);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn job_start_and_pause_need_confirm() {
    let cfg = tmp_cfg("job-confirm");
    bambu(&cfg)
        .args(["job", "start", "/cache/x.gcode"])
        .assert()
        .code(4);
    bambu(&cfg).args(["job", "pause"]).assert().code(4);
    bambu(&cfg).args(["job", "clear-error"]).assert().code(4);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn upload_rejects_expect_guards() {
    // --expect-md5/--expect-plate don't apply with --upload (the local md5 is used
    // directly); reject up front (exit 3) rather than silently ignore. No file or
    // network needed — it fails before any inspection.
    let cfg = tmp_cfg("upload-expect");
    bambu(&cfg)
        .args([
            "job",
            "start",
            "/tmp/whatever.3mf",
            "--upload",
            "--expect-plate",
            "1",
        ])
        .assert()
        .code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn upload_dest_must_keep_the_file_type() {
    // A --dest that flips the .3mf-ness would start the wrong command type for the
    // bytes uploaded; reject it (exit 3) before touching the file or network.
    let cfg = tmp_cfg("upload-dest-type");
    bambu(&cfg)
        .args([
            "job",
            "start",
            "/tmp/model.gcode.3mf",
            "--upload",
            "--dest",
            "/cache/model.gcode",
            "--confirm",
        ])
        .assert()
        .code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn upload_missing_local_file_is_validation_error() {
    // `--upload` reads + inspects the LOCAL file before anything else; a missing
    // path is a clean validation error (exit 3), not a transport/confirm error.
    let cfg = tmp_cfg("upload-missing");
    bambu(&cfg)
        .args([
            "job",
            "start",
            "/no/such/file.gcode.3mf",
            "--upload",
            "--confirm",
        ])
        .assert()
        .code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_without_confirm_is_refused() {
    let cfg = tmp_cfg("gcode-noconfirm");
    bambu(&cfg).args(["gcode", "G28"]).assert().code(4); // CONFIRM_REQUIRED
    let _ = std::fs::remove_dir_all(&cfg);
}

/// Write a `.gcode` sequence next to the throwaway config and return its path.
fn seq_file(cfg: &Path, name: &str, body: &str) -> String {
    let p = cfg.join(name);
    std::fs::write(&p, body).unwrap();
    p.to_string_lossy().into_owned()
}

/// A vendor-shaped sequence: comment header, blank lines, trailing `; \n`.
const SEQ: &str = "; plate swap - v05\n\nG90;\nG28;\n\n; park\nG0 X-10; \\n\n";

#[test]
fn gcode_from_file_dry_run_resolves_the_steps_with_source_lines() {
    // --dry-run resolves the file and stops: no config, no printer, no
    // connection — which is also why this is testable without hardware.
    let cfg = tmp_cfg("gcode-dry");
    let path = seq_file(&cfg, "swap.gcode", SEQ);
    bambu(&cfg)
        .args(["gcode", "--from-file", &path, "--dry-run", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"count\": 3"))
        // The source line numbers are the point: 3/4/7, not 1/2/3.
        .stdout(predicate::str::contains("\"line\": 3"))
        .stdout(predicate::str::contains("\"line\": 4"))
        .stdout(predicate::str::contains("\"line\": 7"))
        .stdout(predicate::str::contains("\"gcode\": \"G0 X-10\""));
    // Human-readable by default, JSON only with --json (as `calibrate --dry-run`).
    bambu(&cfg)
        .args(["gcode", "--from-file", &path, "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("[3/3] line 7: G0 X-10"))
        .stderr(predicate::str::contains("nothing sent"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_from_file_missing_is_validation_error() {
    let cfg = tmp_cfg("gcode-missing");
    bambu(&cfg)
        .args(["gcode", "--from-file", "/no/such/swap.gcode", "--dry-run"])
        .assert()
        .code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_from_file_with_nothing_to_send_is_validation_error() {
    // Comments and blanks only: silently sending zero lines would look like the
    // macro ran, so it's an error, not a no-op success.
    let cfg = tmp_cfg("gcode-empty");
    let empty = seq_file(&cfg, "empty.gcode", "");
    let comments = seq_file(
        &cfg,
        "comments.gcode",
        "; header\n\n   \n; and that's all\n",
    );
    for path in [&empty, &comments] {
        bambu(&cfg)
            .args(["gcode", "--from-file", path, "--dry-run"])
            .assert()
            .code(3); // VALIDATION
    }
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_from_file_unsafe_lines_are_all_named_and_refused() {
    // Vetting happens before the plan is shown, so even --dry-run refuses — and
    // it names EVERY offending line, because the operator confirms the sequence
    // as a unit rather than fixing one line per attempt.
    let cfg = tmp_cfg("gcode-unsafe");
    let path = seq_file(&cfg, "hot.gcode", "M104 S400\nG28\nM109 S500\n");
    bambu(&cfg)
        .args(["gcode", "--from-file", &path, "--dry-run"])
        .assert()
        .code(3) // VALIDATION
        .stderr(predicate::str::contains("line 1: M104 S400"))
        .stderr(predicate::str::contains("line 3: M109 S500"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_takes_a_line_or_a_file_but_not_both_and_not_neither() {
    let cfg = tmp_cfg("gcode-exclusive");
    let path = seq_file(&cfg, "swap.gcode", SEQ);
    // Both: a clap usage error (exit 2), before the file is read.
    bambu(&cfg)
        .args(["gcode", "G28", "--from-file", &path, "--dry-run"])
        .assert()
        .code(2);
    // Neither: nothing to send.
    bambu(&cfg).args(["gcode", "--dry-run"]).assert().code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_from_file_without_confirm_is_refused() {
    // One --confirm covers the whole sequence; without it nothing connects.
    let cfg = tmp_cfg("gcode-seq-noconfirm");
    let path = seq_file(&cfg, "swap.gcode", SEQ);
    bambu(&cfg)
        .args(["gcode", "--from-file", &path])
        .assert()
        .code(4); // CONFIRM_REQUIRED
    let _ = std::fs::remove_dir_all(&cfg);
}

#[cfg(feature = "server")]
#[test]
fn via_serve_unreachable_is_a_transport_error() {
    // --via-serve must NOT silently fall back to a direct MQTT connection when the
    // serve is down: an unreachable serve is a hard transport error (exit 7). Port
    // 1 has no listener, so the connection is refused immediately (no hang). This
    // also exercises the --watch path, whose first poll fails the same way.
    let cfg = tmp_cfg("via-serve-down");
    for extra in [vec![], vec!["--watch"]] {
        let mut args = vec!["status"];
        args.extend(extra);
        args.extend(["--via-serve", "http://127.0.0.1:1"]);
        bambu(&cfg)
            .env_remove("BAMBU_SERVE_URL")
            .args(&args)
            .assert()
            .code(7); // TRANSPORT
    }
    let _ = std::fs::remove_dir_all(&cfg);
}

#[cfg(feature = "relay")]
#[test]
fn emulate_needs_a_printer_to_present() {
    // The emulator stands in for a specific machine, so it needs an identity
    // and something behind it. Without a configured printer there is neither,
    // and a relay answering every read with an empty snapshot would look to
    // Bambu Studio like a printer gone strange rather than one that was never
    // there.
    //
    // `--fake --emulate` is NOT tested here even though this once asserted it
    // failed: it is now a supported mode that serves a synthetic printer, so
    // running it would start a server and hang this test — or, on a host that
    // cannot bind the default ports, "pass" for a reason that has nothing to do
    // with the behaviour. `tests/relay_e2e.rs` exercises it properly, on
    // ephemeral ports it chooses itself.
    let cfg = tmp_cfg("emulate-no-printer");
    bambu(&cfg).args(["serve", "--emulate"]).assert().code(3); // VALIDATION
    let _ = std::fs::remove_dir_all(&cfg);
}

#[cfg(feature = "relay")]
#[test]
fn the_emulate_tuning_flags_require_emulate_itself() {
    // --emulate-host 0.0.0.0 without --emulate would bind nothing and say
    // nothing; clap should reject it instead.
    let cfg = tmp_cfg("emulate-orphan-flags");
    for flag in [
        vec!["--emulate-host", "0.0.0.0"],
        vec!["--emulate-port", "1883"],
        vec!["--emulate-read-only"],
        vec!["--emulate-ftp-port", "2990"],
        vec!["--emulate-no-ftp"],
    ] {
        let mut args = vec!["serve"];
        args.extend(flag);
        bambu(&cfg)
            .args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("--emulate"));
    }
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn file_ls_without_config_is_validation_error() {
    let cfg = tmp_cfg("file-noconf");
    bambu(&cfg).args(["file", "ls"]).assert().code(3); // VALIDATION (no target)
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn config_add_requires_a_printer_name() {
    let cfg = tmp_cfg("add-noname");
    bambu(&cfg)
        .args([
            "config",
            "add",
            "--ip",
            "203.0.113.4",
            "--serial",
            "S",
            "--access-code",
            "C",
            "--model",
            "a1mini",
        ])
        .assert()
        .code(3);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn config_add_list_show_roundtrip_redacts_access_code() {
    let cfg = tmp_cfg("roundtrip");
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "config",
            "add",
            "--ip",
            "192.0.2.9",
            "--serial",
            "0309TEST",
            "--access-code",
            "12345678",
            "--model",
            "a1mini",
            "--set-default",
        ])
        .assert()
        .success();

    bambu(&cfg)
        .args(["config", "list", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"default\""))
        .stdout(predicate::str::contains("a1"));

    bambu(&cfg)
        .args(["config", "show", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("<redacted>"))
        .stdout(predicate::str::contains("12345678").not()); // secret never printed

    let _ = std::fs::remove_dir_all(&cfg);
}

/// Write a config with one profile that owns a relative-path sequence, and the
/// sequence file it names. Returns the config dir.
fn cfg_with_sequence(tag: &str) -> std::path::PathBuf {
    let cfg = tmp_cfg(tag);
    let dir = cfg.join("bambu-rs");
    std::fs::create_dir_all(dir.join("sequences")).unwrap();
    std::fs::write(dir.join("sequences/swap.gcode"), SEQ).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "default_printer = \"a1\"\n\
         [printers.a1]\n\
         ip = \"192.0.2.10\"\n\
         serial = \"SA\"\n\
         model = \"a1mini\"\n\
         mode = \"lan\"\n\
         access_code = \"00000000\"\n\
         [printers.a1.sequences]\n\
         swap = \"sequences/swap.gcode\"\n",
    )
    .unwrap();
    cfg
}

#[test]
fn gcode_sequence_resolves_through_the_profile_from_any_directory() {
    let cfg = cfg_with_sequence("seq-resolve");
    // The path in the config is RELATIVE. Run from a directory that is not the
    // config dir: anchoring to the cwd would break here, which is the whole
    // reason it anchors to the config dir instead.
    let elsewhere = tmp_cfg("seq-resolve-cwd");
    bambu(&cfg)
        .current_dir(&elsewhere)
        .args(["gcode", "--sequence", "swap", "--dry-run", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"count\": 3"))
        .stdout(predicate::str::contains("sequences/swap.gcode"));
    let _ = std::fs::remove_dir_all(&cfg);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

#[test]
fn gcode_sequence_unknown_name_lists_the_defined_ones() {
    let cfg = cfg_with_sequence("seq-unknown");
    bambu(&cfg)
        .args(["gcode", "--sequence", "swaap", "--dry-run"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("swaap"))
        .stderr(predicate::str::contains("swap"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_sequence_refuses_to_run_on_a_different_machine() {
    // A sequence describes one machine's hardware. Selecting profile a1 while
    // pointing the connection elsewhere would send its plate-changer motion to
    // a printer that has no such accessory.
    let cfg = cfg_with_sequence("seq-identity");
    bambu(&cfg)
        .env("BAMBU_IP", "10.0.0.1")
        .args(["gcode", "--sequence", "swap", "--dry-run"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("must not be sent to another"));
    // Same machine spelled out explicitly is harmless, so it still runs.
    bambu(&cfg)
        .env("BAMBU_IP", "192.0.2.10")
        .args(["gcode", "--sequence", "swap", "--dry-run"])
        .assert()
        .success();
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn a_named_profile_beats_stray_env_but_not_flags() {
    // `--printer a1` names the machine; a BAMBU_IP left in the environment, or in
    // a `.env` in the working directory (read silently), used to win over it and
    // point the connection at another printer. Now the profile's own values win,
    // with a note saying what was passed over.
    let cfg = cfg_with_sequence("seq-named");
    bambu(&cfg)
        .env("BAMBU_IP", "10.0.0.1")
        .args([
            "--printer",
            "a1",
            "gcode",
            "--sequence",
            "swap",
            "--dry-run",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("--printer a1 given, so BAMBU_IP"));
    // The same through a `.env` in the working directory.
    std::fs::write(cfg.join(".env"), "BAMBU_IP=10.0.0.1\nBAMBU_SERIAL=SX\n").unwrap();
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "gcode",
            "--sequence",
            "swap",
            "--dry-run",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("BAMBU_IP, BAMBU_SERIAL"));
    std::fs::remove_file(cfg.join(".env")).unwrap();
    // A flag is said for this invocation, so it still wins — and a sequence then
    // refuses to go to the other machine.
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "--ip",
            "10.0.0.1",
            "gcode",
            "--sequence",
            "swap",
            "--dry-run",
        ])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("must not be sent to another"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_sequence_without_a_profile_says_where_sequences_live() {
    let cfg = tmp_cfg("seq-noprofile"); // no config at all
    bambu(&cfg)
        .args(["gcode", "--sequence", "swap", "--dry-run"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("--from-file"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn config_add_refuses_to_overwrite_and_set_edits_in_place() {
    // `add` rebuilds the profile from its flags, so overwriting would destroy
    // everything the flags don't cover — the printer's sequences among them.
    // It refuses; `set` is the way to change one field.
    let cfg = cfg_with_sequence("cfg-set");
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "config",
            "add",
            "--ip",
            "192.0.2.99",
            "--serial",
            "SA",
            "--access-code",
            "00000000",
            "--model",
            "a1mini",
        ])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("config set"));

    bambu(&cfg)
        .args(["--printer", "a1", "config", "set", "--ip", "192.0.2.99"])
        .assert()
        .success();
    let saved = std::fs::read_to_string(cfg.join("bambu-rs/config.toml")).unwrap();
    assert!(saved.contains("192.0.2.99"), "the IP should have changed");
    assert!(
        saved.contains("sequences/swap.gcode"),
        "editing one field must leave the rest alone:\n{saved}"
    );

    // --force is the deliberate "replace it whole", and says so by dropping them.
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "config",
            "add",
            "--ip",
            "192.0.2.1",
            "--serial",
            "SB",
            "--access-code",
            "11111111",
            "--model",
            "a1mini",
            "--force",
        ])
        .assert()
        .success();
    let replaced = std::fs::read_to_string(cfg.join("bambu-rs/config.toml")).unwrap();
    assert!(
        !replaced.contains("sequences/swap.gcode"),
        "--force replaces"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn config_set_needs_a_field_and_an_existing_profile() {
    let cfg = cfg_with_sequence("cfg-set-guard");
    bambu(&cfg)
        .args(["--printer", "a1", "config", "set"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("at least one field"));
    bambu(&cfg)
        .args(["--printer", "nope", "config", "set", "--ip", "1.2.3.4"])
        .assert()
        .code(3);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn gcode_json_keeps_the_shared_outcome_vocabulary() {
    // --json is a contract agents parse: it must stay verified/rejected/
    // unverified like every other command. A fourth value no parser knows
    // would be a silent breakage, and the error paths must keep emitting an
    // object at all. The human line uses the SAME state word and explains what
    // it means for a G-code line, rather than naming a different state.
    let src = std::fs::read_to_string("src/cli.rs").unwrap();
    assert!(
        !src.contains("\"outcome\": \"accepted\""),
        "the JSON vocabulary must not grow an `accepted` variant"
    );
    // The single-line path reports through the shared reporter, which is what
    // keeps the JSON identical across commands.
    assert!(src.contains("report_command_outcome_as("));
}

#[test]
fn a_pre_print_hook_is_disclosed_by_dry_run_and_named_in_config_show() {
    // The hook moves hardware before the print. --dry-run sends nothing, but it
    // must still say the sequence would run, or the preview under-reports what
    // --confirm does.
    let cfg = cfg_with_sequence("hook-dry");
    let toml = cfg.join("bambu-rs/config.toml");
    let mut text = std::fs::read_to_string(&toml).unwrap();
    text.push_str("[printers.a1.hooks]\npre_print = \"swap\"\n");
    std::fs::write(&toml, text).unwrap();

    bambu(&cfg)
        .args(["job", "start", "/x.gcode", "--dry-run"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "pre-print sequence \"swap\" would run",
        ));

    // And it survives a round trip through the config rather than being dropped.
    bambu(&cfg)
        .args(["--printer", "a1", "config", "show", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("pre_print"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn an_unknown_printer_is_an_error_not_a_silent_absence_of_hooks() {
    // Looking the profile up and shrugging at a miss would make --dry-run
    // succeed reporting no hook, while --confirm fails profile validation on
    // the same arguments.
    let cfg = cfg_with_sequence("hook-noprofile");
    bambu(&cfg)
        .args(["--printer", "nope", "job", "start", "/x.gcode", "--dry-run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("nope"));
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn a_dry_run_will_not_call_an_undefined_hook_runnable() {
    // `pre_print = "swpa"` fails the moment --confirm runs it. A preview that
    // announced it anyway would send the operator to the printer expecting a
    // swap — the preview has to fail where the real run would.
    let cfg = cfg_with_sequence("hook-typo");
    let toml = cfg.join("bambu-rs/config.toml");
    let mut text = std::fs::read_to_string(&toml).unwrap();
    text.push_str("[printers.a1.hooks]\npre_print = \"swpa\"\n");
    std::fs::write(&toml, text).unwrap();
    bambu(&cfg)
        .args(["job", "start", "/x.gcode", "--dry-run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("swpa"))
        .stderr(predicate::str::contains("would run").not());
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn no_hooks_suppresses_the_pre_print_sequence() {
    // Recovery case: the plate is already where you want it, so a swap would
    // eject it. The plan has to match the run it previews: with --no-hooks the
    // run sends nothing, so saying the sequence "would run" is simply wrong.
    let cfg = cfg_with_sequence("hook-skip");
    let toml = cfg.join("bambu-rs/config.toml");
    let mut text = std::fs::read_to_string(&toml).unwrap();
    text.push_str("[printers.a1.hooks]\npre_print = \"swap\"\n");
    std::fs::write(&toml, text).unwrap();
    bambu(&cfg)
        .args(["job", "start", "/x.gcode", "--dry-run", "--no-hooks"])
        .assert()
        .success()
        // Asserting the absence, not just the exit status: the previous version
        // of this test passed while the disclosure was still printed.
        .stderr(predicate::str::contains("would run").not());
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn a_hook_never_writes_its_own_result_to_stdout() {
    // The hook delegates to the `gcode` runner, which under --json prints a
    // sequence report. The job-start result is printed too, and two adjacent
    // JSON documents are not a document any parser accepts — so the hook path
    // must be built to emit nothing.
    let src = std::fs::read_to_string("src/cli.rs").unwrap();
    let hook = src
        .split_once("fn run_pre_print_hook")
        .expect("the hook function")
        .1
        .split_once("\nfn ")
        .expect("its end")
        .0;
    assert!(
        hook.contains("emit_result: false"),
        "the pre-print hook must not print a result of its own"
    );
}

#[test]
fn the_human_count_is_worded_the_same_whatever_the_wait_did() {
    // The JSON calls the count `verified` in both cases, so the human line has
    // to as well — a run that waited is not a different measurement, it just
    // carries a stronger caveat. Two wordings for one number is the divergence
    // the `confirms` field was added to end.
    let src = std::fs::read_to_string("src/cli.rs").unwrap();
    assert_eq!(
        src.matches("{}/{} steps ").count(),
        1,
        "one format string for the step count, not one per outcome"
    );
    assert!(src.contains("{}/{} steps verified"));
}

#[test]
fn waiting_for_the_motion_is_not_offered_for_a_single_line() {
    // --wait needs a sequence: a lone line goes through the single-command path,
    // which has no wait. Rejected by clap rather than silently ignored.
    let cfg = cfg_with_sequence("wait-line");
    bambu(&cfg)
        .args(["gcode", "G28", "--confirm", "--wait"])
        .assert()
        .failure();
    let _ = std::fs::remove_dir_all(&cfg);
}

/// A capture that would go unread, and one that cannot be read, both refused
/// before anything binds a port.
///
/// `--fake-report` only reaches the wire through the emulated printer: plain
/// `--fake` serves the dashboard a ramping fake that never looks at it, so the
/// flag was accepted, ignored, and not even opened. And a bad capture used to
/// surface as a panic inside the ticker task — the listeners came up, the
/// producer was already dead, and the failure looked like a printer that had
/// nothing to say.
#[cfg(feature = "relay")]
#[test]
fn a_capture_is_refused_when_it_would_go_unread_or_cannot_be_read() {
    let cfg = tmp_cfg("fake-report");
    let missing = cfg.join("nope.json");

    // No --emulate: nothing would ever read it.
    let out = bambu(&cfg)
        .args([
            "serve",
            "--fake",
            "--fake-report",
            missing.to_str().expect("path is utf-8"),
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("emulate"),
        "it should say what is missing, got:\n{stderr}"
    );

    // With --emulate, the file is opened — and this one is not there.
    let out = bambu(&cfg)
        .args([
            "serve",
            "--fake",
            "--emulate",
            "--fake-report",
            missing.to_str().expect("path is utf-8"),
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("nope.json"),
        "it should name the capture it could not read, got:\n{stderr}"
    );

    // A JSON file that is not a report is refused for what it is, not with a
    // parse error further in.
    let wrong = cfg.join("wrong.json");
    std::fs::write(&wrong, r#"{"hello": "world"}"#).expect("the temp config dir is writable");
    let out = bambu(&cfg)
        .args([
            "serve",
            "--fake",
            "--emulate",
            "--fake-report",
            wrong.to_str().expect("path is utf-8"),
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("pushall") || stderr.contains("`print`"),
        "it should say what the file is missing, got:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

/// The synthetic printer is one captured A1 mini, so it may only claim to be
/// one.
///
/// Detect advertises whatever `--model` says while `get_version` answers from
/// the capture, so any other model has a client told two different things
/// depending on which port it asked — and deriving A1 capabilities for what it
/// believes is a P1S.
#[cfg(feature = "relay")]
#[test]
fn the_synthetic_printer_refuses_to_be_a_model_it_has_no_capture_of() {
    let cfg = tmp_cfg("synthetic-model");
    let out = bambu(&cfg)
        .args(["--model", "p1s", "serve", "--fake", "--emulate"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("a1mini") && stderr.contains("p1s"),
        "it should name both what was asked for and what it can be, got:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

/// A default build has no game in it at all.
///
/// `doom` is off by default, and the whole point of the feature is that a
/// printer CLI does not carry a game's plumbing unless it was asked for. That
/// is an *absence*, which is the kind of thing that quietly stops being true —
/// one `#[cfg(feature = "relay")]` left behind on a flag would put it back in
/// every build and nothing else here would notice.
/// `relay`, so `serve --emulate` exists and the *only* thing missing from the
/// command line below is the game — otherwise this would pass in a build that
/// has no `serve` at all, which proves nothing.
#[cfg(all(feature = "relay", not(feature = "doom")))]
#[test]
fn a_build_without_the_feature_has_never_heard_of_doom() {
    let cfg = tmp_cfg("no-doom");
    let out = bambu(&cfg).args(["serve", "--help"]).assert().success();
    let help = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(
        !help.contains("emulate-doom"),
        "the flag should not exist in this build:\n{help}"
    );
    // And clap refuses it by name rather than ignoring it, which is the
    // difference between "not built with that" and "accepted and did nothing".
    let out = bambu(&cfg)
        .args(["serve", "--fake", "--emulate", "--emulate-doom"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(
        stderr.contains("emulate-doom"),
        "it should be refused for being unknown, not for something else:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

/// The demo's own guard rail, refused before anything is bound.
///
/// `--emulate-doom` turns a printer's movement panel into a game controller.
/// The relay cannot forward an intercepted command by construction, but the
/// flag must still be impossible to point at a machine by accident — so it is
/// refused at the command line, by name, before `serve` starts anything.
#[cfg(feature = "doom")]
#[test]
fn doom_is_refused_unless_the_printer_is_a_fake_one() {
    let cfg = tmp_cfg("doom-gate");
    // A profile for a machine that can move, so the run would otherwise have a
    // perfectly good printer to talk to.
    bambu(&cfg)
        .args([
            "--printer",
            "a1",
            "config",
            "add",
            "--ip",
            "192.0.2.10",
            "--serial",
            "0309FA000000000",
            "--access-code",
            "12345678",
            "--model",
            "a1mini",
        ])
        .assert()
        .success();

    let engine = cfg.join("engine");
    std::fs::write(&engine, "#!/bin/sh\n").unwrap();
    let engine = engine.to_string_lossy().into_owned();

    // Refusals that must each name what is wrong, because "serve failed" and
    // "DOOM was quietly ignored" look the same from outside.
    let cases: [(&str, Vec<&str>); 3] = [
        // No --fake: a real printer is on the other end.
        (
            "fake",
            vec![
                "serve",
                "--emulate",
                "--emulate-doom",
                "--emulate-doom-engine",
                &engine,
            ],
        ),
        // No engine: nothing to draw the frames.
        (
            "emulate-doom-engine",
            vec!["serve", "--fake", "--emulate", "--emulate-doom"],
        ),
        // Both cameras want port 6000 and the liveview.
        (
            "emulate-camera",
            vec![
                "serve",
                "--fake",
                "--emulate",
                "--emulate-camera",
                "bed",
                "--emulate-doom",
                "--emulate-doom-engine",
                &engine,
            ],
        ),
    ];
    for (names, args) in cases {
        let out = bambu(&cfg).args(&args).assert().failure();
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(
            stderr.contains(names),
            "{args:?} should be refused by naming {names:?}, got:\n{stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&cfg);
}

/// Only meaningful where the flag exists: without `relay` there is no
/// `--emulate-camera-interval`, and clap's "unexpected argument" is a different
/// refusal from the one under test.
#[cfg(feature = "relay")]
#[test]
fn a_camera_interval_that_would_panic_or_spin_is_refused_up_front() {
    // These reach `Duration::from_secs_f32` straight from the command line.
    // NaN, infinity and negatives panic there outright; zero polls the camera
    // as fast as it will answer. Clap rejects all four before any of that.
    // Asserting only `.failure()` would prove nothing: this command also fails
    // for want of a configured printer, whatever the interval says. The message
    // has to name the flag.
    let cfg = tmp_cfg("camera-interval");
    // `=` rather than a separate argument: a bare `-1` is read as a flag, and
    // the refusal then comes from clap's argument matching instead of from the
    // check under test.
    for bad in ["NaN", "inf", "-1", "0"] {
        let out = bambu(&cfg)
            .args([
                "serve",
                "--emulate",
                "--emulate-camera",
                "bed",
                &format!("--emulate-camera-interval={bad}"),
            ])
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(
            stderr.contains("emulate-camera-interval"),
            "{bad:?} should be refused by name, got:\n{stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn an_unreadable_hms_db_stops_a_watched_command_before_it_reaches_the_printer() {
    let cfg = tmp_cfg("hmsdb-before-send");
    // Nothing answers at this address: reaching the printer would fail with
    // exit 7, so exit 3 shows the table was checked first.
    let base = [
        "--ip",
        "127.0.0.1",
        "--mqtt-port",
        "9",
        "--serial",
        "X",
        "--access-code",
        "12345678",
        "--model",
        "a1mini",
        "--hms-db",
        "/nonexistent/hms.json",
    ];
    for cmd in [
        &["calibrate", "--confirm", "--watch"][..],
        &[
            "job",
            "start",
            "/x.gcode.3mf",
            "--confirm",
            "--watch",
            "--no-hooks",
        ][..],
        &[
            "job",
            "start",
            "--upload",
            "local.gcode",
            "--overwrite",
            "--confirm",
            "--watch",
            "--no-hooks",
        ][..],
    ] {
        std::fs::write(cfg.join("local.gcode"), "G28\n").unwrap();
        let out = bambu(&cfg).args(base).args(cmd).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{cmd:?}: {err}");
        assert!(err.contains("HMS table"), "{cmd:?}: {err}");
    }
}

/// Two profiles: the one discovery should move, with fields a rewrite could
/// lose (access code, sequences), and an unrelated one that must not change.
fn cfg_for_discovery(tag: &str) -> PathBuf {
    let cfg = tmp_cfg(tag);
    std::fs::create_dir_all(cfg.join("bambu-rs")).unwrap();
    std::fs::write(
        cfg.join("bambu-rs/config.toml"),
        r#"default_printer = "a1"

[printers.a1]
ip = "192.0.2.99"
serial = "030ABC000000000"
model = "a1mini"
mode = "lan"
access_code = "11223344"

[printers.a1.sequences]
swap = "sequences/swap.gcode"

[printers.other]
ip = "192.0.2.50"
serial = "OTHERSERIAL0000"
model = "a1mini"
mode = "lan"
access_code = "55667788"
"#,
    )
    .unwrap();
    cfg
}

/// Send the captured announcement to the discovery port until `stop`, each
/// from a fresh socket so SO_REUSEPORT spreads them over every listener.
fn announce_until(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    let fixture = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ssdp-notify-n1.txt"
    ))
    .unwrap();
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let _ = tx.send_to(&fixture, ("127.0.0.1", 2021));
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    })
}

#[test]
fn discover_update_profile_moves_only_the_matching_profiles_ip() {
    let cfg = cfg_for_discovery("discover-update");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = announce_until(stop.clone());
    let out = bambu(&cfg)
        .args(["discover", "--seconds", "10", "--update-profile"])
        .output()
        .unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let saved = std::fs::read_to_string(cfg.join("bambu-rs/config.toml")).unwrap();
    let doc: toml::Table = saved.parse().unwrap();
    let a1 = &doc["printers"]["a1"];
    assert_eq!(a1["ip"].as_str(), Some("192.0.2.10"), "{saved}");
    assert_eq!(a1["access_code"].as_str(), Some("11223344"), "{saved}");
    assert_eq!(
        a1["sequences"]["swap"].as_str(),
        Some("sequences/swap.gcode"),
        "{saved}"
    );
    assert_eq!(
        doc["printers"]["other"]["ip"].as_str(),
        Some("192.0.2.50"),
        "{saved}"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn discover_leaves_the_config_alone_unless_asked_and_heard() {
    let cfg = cfg_for_discovery("discover-untouched");
    let path = cfg.join("bambu-rs/config.toml");
    let before = std::fs::read(&path).unwrap();

    // Listing only, even while the profile's printer announces itself.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sender = announce_until(stop.clone());
    let out = bambu(&cfg)
        .args(["discover", "--seconds", "2"])
        .output()
        .unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "listing must not write"
    );

    // Asked to update, but the printer never answers: exit 6, nothing written.
    bambu(&cfg)
        .args([
            "--printer",
            "other",
            "discover",
            "--seconds",
            "1",
            "--update-profile",
        ])
        .assert()
        .code(6);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a timeout must not write"
    );
    let _ = std::fs::remove_dir_all(&cfg);
}
