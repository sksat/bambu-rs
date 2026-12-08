//! The `bambu` command-line interface (behind the `cli` feature).
//!
//! Thin layer over the library: parse args, resolve a connection target, call
//! the client, format output. Agent contract: human-readable output by default,
//! machine-readable JSON to stdout with `--json` (no TTY auto-detection — output
//! format depends only on the flag); a semantic exit-code scheme; the access
//! code is never printed.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::camera::{CameraClient, CameraError};
use crate::client::{
    ClientError, CommandOutcome, LanMqttClient, SequenceRun, SettleOutcome, StatusSource,
    VerifyStage, WatchEnd, WatchStep,
};
use crate::config::{self, Config, ConfigError, Overrides, Profile, ResolvedTarget};
use crate::core::capability::{self, ControlAssessment, ControlRefusal};
use crate::core::command::{
    AmsControl, AmsFilamentSetting, Command as ProtoCommand, LedNode, SpeedLevel, TimelapseControl,
};
use crate::core::hms_table::HmsTable;
use crate::core::park::ParkTuning;
use crate::core::project::{self, PlateInspection};
use crate::core::report::ReportState;
use crate::core::safety::TempLimits;
use crate::core::sequence;
use crate::core::stage::Stage;
use crate::core::start::{self, PrintStartParams};
use crate::core::status::{GcodeState, PrinterStatus};
use crate::core::timelapse::{ActivityAction, CaptureAction, CaptureSession, PrintActivitySession};
use crate::core::version::Module;
use crate::core::watch::{Tracker, Transition};
use crate::ftp::{FtpError, FtpsClient};
use crate::hms_db::{self, HmsDbError};
use crate::park::{DECODE_H, DECODE_W, ParkCapture, ParkEvent, run_park_camera};

/// Exit codes (a subset of the documented scheme).
mod exit {
    pub const GENERAL: u8 = 1;
    pub const VALIDATION: u8 = 3;
    pub const CONFIRM_REQUIRED: u8 = 4;
    pub const PRINTER_BUSY: u8 = 5;
    pub const VERIFY_TIMEOUT: u8 = 6;
    pub const TRANSPORT: u8 = 7;
    pub const DEVICE_REJECTED: u8 = 8;
}

#[derive(Parser)]
#[command(
    name = "bambu",
    version,
    about = "Monitor and drive Bambu Lab printers over the LAN"
)]
struct Cli {
    /// Printer profile to use (defaults to the configured default).
    #[arg(long, global = true)]
    printer: Option<String>,
    /// Override the printer IP address.
    #[arg(long, global = true)]
    ip: Option<String>,
    /// Override the serial number.
    #[arg(long, global = true)]
    serial: Option<String>,
    /// Override the LAN access code.
    #[arg(long, global = true)]
    access_code: Option<String>,
    /// Override the model (e.g. a1mini).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Override the MQTT port (default 8883). Only needed to reach a
    /// `serve --emulate` relay that had to bind elsewhere — a real printer is
    /// always on 8883.
    #[arg(long, global = true, env = "BAMBU_MQTT_PORT")]
    mqtt_port: Option<u16>,
    /// Override the FTPS port (default 990), for the same reason: 990 is
    /// privileged, so a relay often cannot have it.
    #[arg(long, global = true, env = "BAMBU_FTPS_PORT")]
    ftps_port: Option<u16>,
    /// Override the device-detect port (default 3000), for the same reason.
    /// Only `serve --emulate` uses it, to ask the printer who it is.
    #[arg(long, global = true, env = "BAMBU_DETECT_PORT")]
    detect_port: Option<u16>,
    /// Override the chamber-camera port (default 6000), for the same reason.
    #[arg(long, global = true, env = "BAMBU_CAMERA_PORT")]
    camera_port: Option<u16>,
    /// Emit machine-readable JSON (default output is human-readable).
    #[arg(long, global = true)]
    json: bool,
    /// Bambu's code table to describe HMS alerts and `print_error` with. When
    /// omitted, Bambu Studio's cached copy for this printer is used if present.
    #[arg(long, global = true, env = "BAMBU_HMS_DB", value_name = "PATH")]
    hms_db: Option<std::path::PathBuf>,
    /// Language of the descriptions, as named in the table file.
    #[arg(long, global = true, env = "BAMBU_HMS_LANG", default_value = "en")]
    hms_lang: String,
    /// Read through a running `bambu serve`'s HTTP API instead of opening a
    /// direct MQTT connection — lower latency, since serve already holds a live
    /// delta-merged snapshot (a cold connect+pushall costs seconds). Only the
    /// open reads honor it (`status`, `status --watch`); writes still go direct.
    /// e.g. `http://127.0.0.1:8088`. (Needs no access code — reads are open.)
    #[cfg(feature = "server")]
    #[arg(long, global = true, env = "BAMBU_SERVE_URL", value_name = "URL")]
    via_serve: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage saved printer profiles.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Print a status snapshot; with --watch, monitor continuously.
    Status {
        /// Continuously monitor: print live updates and do NOT stop at job
        /// completion (runs until --timeout or Ctrl-C). To watch a print *to
        /// completion*, use `job start --watch`.
        #[arg(long)]
        watch: bool,
        /// With --watch, poll every N seconds (sends `pushall`) for a higher
        /// data rate, like Bambu Studio. Default: passive (printer's ~2s push).
        #[arg(long)]
        interval: Option<u64>,
        /// With --watch, give up only after NO report for this many seconds
        /// (resets while the printer responds; drops auto-reconnect). Default 2m.
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Show the printer's firmware/module inventory and resolved capabilities.
    Info,
    /// Decode the active HMS (Health Management System) alerts.
    Hms,
    /// Start, pause, resume, stop, or dismiss the error of a print job.
    Job {
        #[command(subcommand)]
        action: JobAction,
    },
    /// Transfer files to/from the printer over FTPS.
    File {
        #[command(subcommand)]
        action: FileAction,
    },
    /// Camera operations (A1/P1 chamber-image stream).
    Camera {
        #[command(subcommand)]
        action: CameraAction,
    },
    /// Timelapse: toggle printer-side recording, fetch videos, or drive an
    /// external camera from the print's own layer events.
    Timelapse {
        #[command(subcommand)]
        action: TimelapseAction,
    },
    /// Turn a light on or off (control test; low-risk).
    Light {
        /// "on" or "off".
        #[arg(value_parser = ["on", "off"])]
        state: String,
        /// Which light: chamber (default) or work. `work` is [spec] — not every
        /// model has one (this A1 mini only reports `chamber_light`).
        #[arg(long, default_value = "chamber", value_parser = ["chamber", "work"])]
        node: String,
        /// Watch the report for this many seconds after sending.
        #[arg(long, default_value_t = 8)]
        timeout: u64,
    },
    /// Set the print-speed profile (can be sent mid-print; reversible).
    Speed {
        /// Speed level.
        #[arg(value_parser = ["silent", "standard", "sport", "ludicrous"])]
        level: String,
        /// Watch the report for this many seconds to confirm spd_lvl changed.
        #[arg(long, default_value_t = 8)]
        timeout: u64,
    },
    /// AMS operations (control, filament change, tray settings). Mostly [spec]
    /// — derived from OpenBambuAPI — except `set-filament`, which is confirmed
    /// on a real A1 mini AMS Lite (see its help).
    Ams {
        #[command(subcommand)]
        action: AmsAction,
    },
    /// Run printer calibration. With no routine flags it runs them ALL (the default);
    /// pass any of --bed-level/--vibration/--motor-noise to run just those.
    Calibrate {
        #[command(flatten)]
        args: CalibrateArgs,
    },
    /// Send a raw G-code line — or a whole `.gcode` sequence with --from-file —
    /// and watch the report (control; needs --confirm).
    Gcode {
        /// The G-code line, e.g. "G28" (home all axes). Omit when using --from-file.
        line: Option<String>,
        /// Send every line of this `.gcode` file in order instead of a single
        /// line, over one connection, each line verified before the next. For
        /// control macros — parking the head, driving a plate changer — not for
        /// printing (use `job start` for that). Comments and blank lines are
        /// skipped; the sequence stops at the first line that fails, naming it,
        /// so a half-finished motion can be recovered deliberately.
        #[arg(long, conflicts_with = "line")]
        from_file: Option<String>,
        /// Run one of the selected printer's named sequences (see
        /// `[printers.<name>.sequences]` in the config, and `config show`).
        ///
        /// Macros are per-MACHINE, not per-model: the coordinates depend on what
        /// is bolted to that unit. Naming the vendor's `.gcode` file in the
        /// profile is all the support such an accessory needs.
        #[arg(long, conflicts_with_all = ["line", "from_file"])]
        sequence: Option<String>,
        /// Required to actually send a control command. With --from-file one
        /// --confirm covers the whole sequence (review it with --dry-run first).
        #[arg(long)]
        confirm: bool,
        /// Override the static safety check (over-limit temps, cold extrusion).
        #[arg(long)]
        force: bool,
        /// Show what would be sent, without sending it (safe).
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for the printer to confirm ONE line (and, separately,
        /// to connect) — not a budget for the whole run: a sequence that dwells
        /// is legitimately minutes long.
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Don't return until the motion has actually finished.
        ///
        /// Without this, the command returns at the last acknowledgement — which
        /// the printer sends on receipt, not on completion, so the machine is
        /// still moving. Use it before doing anything that assumes the sequence
        /// is done. Sequences only (`--from-file` / `--sequence`).
        #[arg(long, requires_all = ["confirm"], conflicts_with = "line")]
        wait: bool,
        /// Seconds to wait for the motion under --wait before giving up.
        #[arg(long, default_value_t = config::DEFAULT_SETTLE_SECS, requires = "wait")]
        wait_timeout: u64,
    },
    /// Reboot the printer (disruptive; needs --confirm). The printer drops the
    /// connection and restarts (~1–2 min) and may rejoin DHCP on a new IP.
    Reboot {
        /// Required — the printer will disconnect and restart.
        #[arg(long)]
        confirm: bool,
    },
    /// Serve the monitoring + control HTTP API (and the web dashboard SPA when
    /// built with the `dashboard` feature).
    #[cfg(feature = "server")]
    #[command(alias = "dashboard")]
    Serve {
        /// Bind host. Default 127.0.0.1; a non-loopback host serves over the
        /// network (without --password, control is open — a warning is printed).
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port.
        #[arg(long, default_value_t = 8088)]
        port: u16,
        /// Password gating control (write) requests. Reads are always open; if
        /// omitted, control is open too. May also be set via $BAMBU_SERVE_PASSWORD.
        #[arg(long, env = "BAMBU_SERVE_PASSWORD")]
        password: Option<String>,
        /// Serve deterministic fake data (no printer needed; for demos/E2E).
        #[arg(long)]
        fake: bool,
        /// Have `--fake` speak a captured report from a real printer instead of
        /// the bundled one. Takes a `pushall` capture (either the raw report or
        /// the envelope `tools/capture_pushall.py` writes).
        ///
        /// The bundled fixture is one A1 mini on one day, and a client may care
        /// about a field that machine lacked or a value it happened to hold —
        /// Bambu Studio refuses to finish connecting to the bundled one and
        /// accepts a capture taken from the same printer months later.
        ///
        /// Needs `--emulate` as well as `--fake`: the capture is what the
        /// emulated printer says on the wire, and plain `--fake` serves the
        /// dashboard a ramping fake that never reads it.
        #[cfg(feature = "relay")]
        #[arg(
            long,
            value_name = "PUSHALL_JSON",
            requires = "fake",
            requires = "emulate"
        )]
        fake_report: Option<std::path::PathBuf>,
        /// Poll the printer every N seconds for live updates (default: passive).
        #[arg(long)]
        interval: Option<u64>,
        /// External IP-camera snapshot URL(s) the dashboard proxies (single JPEG
        /// per GET, e.g. an ATOM Cam `http://HOST/cgi-bin/get_jpeg.cgi`). Repeat the
        /// flag for multiple cameras, optionally labelling each as `label=url`. The
        /// dashboard shows them as tabs and can add/remove more at runtime. May also
        /// be set via $BAMBU_CAMERA_URL (comma-separated).
        #[arg(long, env = "BAMBU_CAMERA_URL", value_delimiter = ',')]
        camera_url: Vec<String>,
        /// Seed external cameras from a JSON file — a list of
        /// `{ "label"?, "url", "stream_url"?, "park_tuning"? }`, the same shape as
        /// `/api/camera/config`. Unlike `--camera-url` this can carry a stream URL and
        /// per-camera park tuning (so a camera is live-park-capable from launch). Seeded
        /// after any `--camera-url`; all remain editable at runtime.
        #[arg(long, value_name = "PATH")]
        cameras_config: Option<std::path::PathBuf>,
        /// Serve every configured printer, not just the selected one.
        ///
        /// Each gets its own paths under `/api/printers/<name>/...`, its own
        /// status stream, files, camera and timelapse. The selected (or default)
        /// printer keeps answering on the unprefixed `/api/...` paths too, so
        /// nothing already written against them changes.
        // Refused with --fake rather than ignored: fake mode serves one
        // synthetic printer and never reads the config, so accepting the pair
        // would run a command that does not do what the flag promises.
        #[arg(long, conflicts_with = "fake")]
        all_printers: bool,
        /// Slicer binary for `/api/slice`, instead of auto-detecting one.
        ///
        /// Auto-detection looks for `orca-slicer` on PATH, then Bambu Studio at
        /// /opt/bambustudio-bin. Passing this makes the choice explicit: if the
        /// path is wrong, serve says so rather than quietly slicing with a
        /// different install.
        #[arg(long, value_name = "PATH")]
        slicer_bin: Option<std::path::PathBuf>,
        /// Bambu profile bundle to slice from (the directory holding
        /// `machine/`, `process/` and `filament/`, e.g.
        /// /opt/orca-slicer/resources/profiles/BBL). Defaults to the bundle
        /// shipped beside the slicer binary.
        #[arg(long, value_name = "DIR")]
        slicer_profiles: Option<std::path::PathBuf>,
        /// Give up on a slice after this many seconds. A GL-less host can wedge
        /// the slicer outright; a big model on a slow machine just needs longer.
        #[arg(long, default_value_t = 600)]
        slice_timeout_secs: u64,
        /// Also emulate the printer in Local Mode, so Bambu Studio (or
        /// OrcaSlicer, or Home Assistant) can connect to THIS host instead of
        /// to the printer. serve holds the one real LAN connection and relays
        /// for everyone, which is how a slicer and this dashboard can watch the
        /// same print at once. Clients authenticate with the printer's own
        /// serial and access code. Monitoring, control and sending a print all
        /// relay (the last needs the FTP server — see --emulate-ftp-port).
        #[cfg(feature = "relay")]
        #[arg(long)]
        emulate: bool,
        /// Bind host for the emulated printer. Default 127.0.0.1 (this machine
        /// only); use 0.0.0.0 to let a client on the LAN reach it.
        #[cfg(feature = "relay")]
        #[arg(long, default_value = "127.0.0.1", requires = "emulate")]
        emulate_host: String,
        /// Bind port for the emulated printer. 8883 is where a client looks.
        #[cfg(feature = "relay")]
        #[arg(long, default_value_t = 8883, requires = "emulate")]
        emulate_port: u16,
        /// Relay reads but refuse control: a client can watch the printer
        /// through this, and cannot move or heat it (and cannot upload).
        #[cfg(feature = "relay")]
        #[arg(long, requires = "emulate")]
        emulate_read_only: bool,
        /// Port for the emulated printer's FTP server, which is what makes
        /// "send print" from Bambu Studio work: it uploads the sliced file
        /// before starting the job. 990 is privileged — if binding fails, grant
        /// the capability with `sudo setcap cap_net_bind_service=+ep $(which
        /// bambu)` or choose a port your client can be told about.
        #[cfg(feature = "relay")]
        #[arg(long, default_value_t = 990, requires = "emulate")]
        emulate_ftp_port: u16,
        /// Don't serve FTP at all. Monitoring and control still relay; sending a
        /// print does not.
        #[cfg(feature = "relay")]
        #[arg(long, requires = "emulate")]
        emulate_no_ftp: bool,
        /// Confine the FTP relay's passive data ports to this inclusive range,
        /// e.g. `50000-50100`. A passive transfer opens a second connection on
        /// a port chosen at the time, so behind a deny-by-default firewall
        /// every transfer is blocked even with the control port allowed —
        /// pinning the range lets one rule cover them all. Default: any
        /// ephemeral port.
        #[cfg(feature = "relay")]
        #[arg(long, value_name = "FIRST-LAST", requires = "emulate")]
        emulate_pasv_ports: Option<String>,
        /// Port for the device-detect probe, which is what makes Bambu Studio's
        /// "add printer by IP" work: it knocks here *before* MQTT and abandons
        /// the whole attempt, silently, if nothing answers. 3000 is where a
        /// client looks; moving it means Studio will not find this relay.
        #[cfg(feature = "relay")]
        #[arg(long, default_value_t = 3000, requires = "emulate")]
        emulate_detect_port: u16,
        /// The TLS variant of the detect port. A real printer serves both.
        #[cfg(feature = "relay")]
        #[arg(long, default_value_t = 3002, requires = "emulate")]
        emulate_detect_tls_port: u16,
        /// Don't serve the detect probe. Everything else still relays; a client
        /// already pointed at this host keeps working, but a new one cannot add
        /// it by IP.
        #[cfg(feature = "relay")]
        #[arg(long, requires = "emulate")]
        emulate_no_detect: bool,
        /// Show one of the configured cameras (by label) as the printer's own
        /// chamber camera, so a client's liveview displays it. Without this the
        /// camera port is not served at all and a liveview stays empty — which
        /// is honest, and the right default: presenting one machine's video as
        /// another's should be asked for, not inferred from a camera happening
        /// to be configured.
        #[cfg(feature = "relay")]
        #[arg(long, value_name = "LABEL", requires = "emulate")]
        emulate_camera: Option<String>,
        /// The address to tell clients the printer is at. Required when binding
        /// to 0.0.0.0, which names no address: the printer's own report carries
        /// its LAN address, and a client uses that for the camera and for file
        /// transfer — so relaying it unchanged sends both past this relay.
        #[cfg(feature = "relay")]
        #[arg(long, value_name = "IP", requires = "emulate")]
        emulate_advertise: Option<std::net::Ipv4Addr>,
        /// Port for the substituted camera. 6000 is where a client looks.
        #[cfg(feature = "relay")]
        #[arg(long, default_value_t = 6000, requires = "emulate_camera")]
        emulate_camera_port: u16,
        /// How often to fetch, for a camera that offers single snapshots rather
        /// than a stream. Required in that case: the right rate depends on the
        /// camera and the network, so there is no default worth guessing.
        #[cfg(feature = "relay")]
        #[arg(
            long,
            value_name = "SECONDS",
            requires = "emulate_camera",
            value_parser = parse_camera_interval
        )]
        emulate_camera_interval: Option<f32>,
        /// Play DOOM through the printer's controls: the chamber camera shows
        /// the game and the movement panel plays it. Jog Y walks, jog X turns,
        /// jog Z strafes, home fires, the chamber light is the use key, and the
        /// four print-speed levels are the four weapon slots. Every one of
        /// those commands is consumed and never forwarded, which is why this
        /// requires --fake: it only runs in front of a printer that cannot
        /// move. Needs an engine built by tools/doom/build.sh.
        #[cfg(feature = "doom")]
        #[arg(
            long,
            requires_all = ["emulate", "fake", "emulate_doom_engine"],
            conflicts_with_all = ["emulate_camera", "emulate_read_only"],
        )]
        emulate_doom: bool,
        /// The DOOM engine to run — the program built by tools/doom/build.sh.
        /// No default: it is something you built, and guessing where would turn
        /// "not built yet" into "the demo is broken".
        #[cfg(feature = "doom")]
        #[arg(long, value_name = "PATH", requires = "emulate_doom")]
        emulate_doom_engine: Option<std::path::PathBuf>,
        /// An argument for the engine, repeated once per argument — the WAD and
        /// the starting level are DOOM's business, not the relay's. Typically
        /// `--emulate-doom-arg -iwad --emulate-doom-arg /path/to/doom1.wad
        /// --emulate-doom-arg -warp --emulate-doom-arg 1 --emulate-doom-arg 1`.
        // `allow_hyphen_values`, because every argument DOOM takes starts with
        // a hyphen and clap would otherwise read `-iwad` as a flag of ours and
        // refuse to start.
        #[cfg(feature = "doom")]
        #[arg(
            long,
            value_name = "ARG",
            requires = "emulate_doom",
            allow_hyphen_values = true
        )]
        emulate_doom_arg: Vec<String>,
        /// Port for the game's picture, which is served as the chamber camera.
        /// 6000 is where a client looks.
        #[cfg(feature = "doom")]
        #[arg(long, default_value_t = 6000, requires = "emulate_doom")]
        emulate_doom_port: u16,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Create a profile (named by --printer). Refuses to overwrite an existing
    /// one — use `config set` to change fields, or --force to replace it whole.
    Add {
        #[arg(long)]
        ip: String,
        #[arg(long)]
        serial: String,
        #[arg(long)]
        access_code: String,
        #[arg(long)]
        model: String,
        /// Make this the default profile.
        #[arg(long)]
        set_default: bool,
        /// Replace an existing profile entirely, discarding anything not given
        /// here (including its sequences).
        #[arg(long)]
        force: bool,
    },
    /// Change fields of an existing profile, leaving the rest alone.
    ///
    /// This is the way to fix an IP after a DHCP change. `add` rebuilds the
    /// whole profile from its flags, so using it to edit means retyping every
    /// field and silently dropping anything the flags don't cover.
    Set {
        #[arg(long)]
        ip: Option<String>,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        access_code: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Make this the default profile.
        #[arg(long)]
        set_default: bool,
    },
    /// List saved profiles.
    List,
    /// Show a profile (access code redacted).
    Show,
}

#[derive(Subcommand)]
enum JobAction {
    /// Start a print of a file already on the printer (.gcode or .gcode.3mf).
    /// With --upload, FILE is instead a LOCAL path that's uploaded first.
    Start {
        /// On-printer path (e.g. /foo.gcode.3mf), or — with --upload — a LOCAL
        /// file to upload then print.
        file: String,
        /// Upload FILE (a local path) to the printer, then print it. The remote
        /// path defaults to /<basename> (override with --dest).
        #[arg(long)]
        upload: bool,
        /// With --upload, the on-printer destination path (default /<basename>).
        #[arg(long)]
        dest: Option<String>,
        /// With --upload, replace the destination if it already exists (default:
        /// refuse, to avoid clobbering a file mid-print).
        #[arg(long)]
        overwrite: bool,
        /// Plate number (for .3mf project files).
        #[arg(long, default_value_t = 1)]
        plate: u32,
        /// Use the AMS with this mapping: comma-separated tray indices per
        /// filament, -1 = external spool (e.g. "0,-1").
        #[arg(long)]
        ams_map: Option<String>,
        /// Build-plate type.
        #[arg(long, default_value = "auto")]
        bed_type: String,
        /// Record a printer-side timelapse for this print (sets the
        /// project_file `timelapse` flag). Needs a working built-in camera.
        #[arg(long)]
        timelapse: bool,
        /// Show the resolved command JSON without sending it (safe).
        #[arg(long)]
        dry_run: bool,
        /// Required to actually start a print.
        #[arg(long)]
        confirm: bool,
        /// Don't run the profile's pre-print sequence. For recovery: when the
        /// plate is already where you want it, a swap would eject it.
        #[arg(long)]
        no_hooks: bool,
        /// Guard: refuse unless the on-printer file's plate-gcode md5 matches
        /// this (case-insensitive). Get it from `--dry-run`. (.3mf only.)
        #[arg(long)]
        expect_md5: Option<String>,
        /// Guard: refuse unless --plate equals this. (.3mf only.)
        #[arg(long)]
        expect_plate: Option<u32>,
        /// After starting, watch the job to completion and detect anomalies
        /// (a device error or a FAILED state exits non-zero).
        #[arg(long)]
        watch: bool,
        /// With --watch, give up watching after this many seconds (default 6h).
        #[arg(long, default_value_t = 21600)]
        watch_timeout: u64,
        /// With --watch, poll every N seconds (sends `pushall`) for a higher
        /// data rate, like Bambu Studio. Default: passive.
        #[arg(long)]
        interval: Option<u64>,
    },
    /// Follow the job that is already running — e.g. after a pause was
    /// resumed — reconnecting through drops, and report pauses, resumes and
    /// device errors as they happen. Exits like `job start --watch`: 0 when the
    /// job finishes, 1 when it fails, 8 when a device error appears; 3 when no
    /// job is running, 6 when the printer stops reporting. A pause without a
    /// device error (one from the screen, say) is reported and watched through.
    Watch {
        /// Keep watching through device errors, reporting each, instead of
        /// exiting with 8 on the first one.
        #[arg(long)]
        through_errors: bool,
        /// Give up after this many seconds in total (default 6h).
        #[arg(long, default_value_t = 21600)]
        watch_timeout: u64,
        /// Give up once no report has arrived for this many seconds, reconnect
        /// attempts included (default 2m). Direct connections only: serve's
        /// status does not say how old it is, so with --via-serve this is
        /// refused rather than ignored.
        #[arg(long)]
        stall_timeout: Option<u64>,
        /// Poll every N seconds (sends `pushall`) for a higher data rate.
        /// Default: passive. With --via-serve, the poll interval (default 2s).
        #[arg(long)]
        interval: Option<u64>,
    },
    /// Pause the current print (needs --confirm).
    Pause {
        #[arg(long)]
        confirm: bool,
    },
    /// Resume a paused print (needs --confirm).
    Resume {
        #[arg(long)]
        confirm: bool,
    },
    /// Stop (cancel) the current print — irreversible (needs --confirm).
    Stop {
        #[arg(long)]
        confirm: bool,
    },
    /// Dismiss a print error (`clean_print_error`) — the way Bambu Studio clears
    /// an error popup so the printer can leave FAILED without a reboot. Narrow:
    /// it only acknowledges the error, it does not stop/resume/clear the job or
    /// the bed. Needs --confirm.
    ClearError {
        #[arg(long)]
        confirm: bool,
    },
}

/// `calibrate` flags: which routines to run, plus the shared run/verify knobs. Mirrors the
/// dashboard's picker — selecting none runs them all (the common "full calibration").
#[derive(clap::Args)]
struct CalibrateArgs {
    /// Auto-level the heated bed.
    #[arg(long)]
    bed_level: bool,
    /// Vibration / resonance compensation.
    #[arg(long)]
    vibration: bool,
    /// Motor-noise (current) calibration.
    #[arg(long)]
    motor_noise: bool,
    /// Show what would run, without sending it (safe).
    #[arg(long)]
    dry_run: bool,
    /// Required to actually run calibration (it moves the hardware).
    #[arg(long)]
    confirm: bool,
    /// After starting, watch the printer report until calibration finishes.
    #[arg(long)]
    watch: bool,
    /// With --watch, give up watching after this many seconds (default 1h).
    #[arg(long, default_value_t = 3600)]
    watch_timeout: u64,
    /// With --watch, poll every N seconds (sends `pushall`) for a higher data
    /// rate. Default: passive (wait for the printer's own pushes).
    #[arg(long)]
    interval: Option<u64>,
}

#[derive(Subcommand)]
enum TimelapseAction {
    /// Enable printer-side timelapse recording (camera.ipcam_timelapse).
    Enable {
        /// Watch the report for this many seconds to confirm the setting.
        #[arg(long, default_value_t = 8)]
        timeout: u64,
    },
    /// Disable printer-side timelapse recording (camera.ipcam_timelapse).
    Disable {
        #[arg(long, default_value_t = 8)]
        timeout: u64,
    },
    /// List recorded timelapse files on the printer (FTPS /timelapse).
    List,
    /// Download a recorded timelapse file from the printer.
    Get {
        /// File name under /timelapse (or a full on-printer path).
        name: String,
        /// Local output path (default: the file's basename in the CWD).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Drive an EXTERNAL camera: watch the active print and run a capture
    /// command on each new layer (works even with no/!broken built-in camera).
    ///
    /// The capture command goes after `--` and runs as argv (no shell), so its
    /// own flags are fine. Tokens {frame} (the numbered output path), {layer} and
    /// {outdir} are substituted. E.g. an ATOM Cam / IP camera:
    ///   bambu timelapse capture --out-dir ./tl -- \
    ///     curl -s -m 15 -o {frame} http://$ATOMCAM_HOST/cgi-bin/get_jpeg.cgi
    Capture {
        /// Directory for captured frames (created if missing).
        #[arg(long, default_value = "./timelapse")]
        out_dir: std::path::PathBuf,
        /// Capture every Nth layer (1 = every layer).
        #[arg(long, default_value_t = 1)]
        every: u64,
        /// Frame file extension used for {frame} paths.
        #[arg(long, default_value = "jpg")]
        ext: String,
        /// Poll the printer every N seconds (sends `pushall`) for a higher layer
        /// detection rate. Default: passive (printer's ~2s push).
        #[arg(long)]
        interval: Option<u64>,
        /// Give up watching after this many seconds (default 6h).
        #[arg(long, default_value_t = 21600)]
        timeout: u64,
        /// Wait for a print to start instead of requiring one already running:
        /// sit through idle/finished states (and a stale error from the last
        /// print) and begin capturing once the print becomes active. Lets you
        /// launch this BEFORE starting the print. Bounded by --timeout.
        #[arg(long)]
        wait: bool,
        /// The capture command (after `--`), as argv: program then args, with
        /// {frame}/{layer}/{outdir} tokens. Run directly, never via a shell.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 1.., value_name = "CMD")]
        on_layer_cmd: Vec<String>,
    },
    /// Live "parked frame per layer" preview from a camera's MJPEG /stream — the
    /// in-process miner, no MQTT/printer connection needed (it reads the camera, not
    /// the printer). Updates <out>/latest_park.jpg each layer in near-real-time (point an
    /// auto-reloading viewer at it, e.g. `feh --reload 1 <out>/latest_park.jpg`) and
    /// accumulates park_*.jpg + parks.jsonl. Ctrl-C stops cleanly. Needs ffmpeg.
    ///
    ///   bambu timelapse park http://<host>/stream --config tuning.json --out ./live \
    ///     --serve http://<serve-host>:8088 --assemble timelapse.mp4
    Park {
        /// The camera's MJPEG stream URL, e.g. http://<host>/stream.
        stream_url: String,
        /// Per-camera detection tuning JSON (copy the skill's tuning.example.json and
        /// calibrate). There are deliberately NO defaults — a missing knob is an error,
        /// because the right values depend on where the camera and printer sit.
        #[arg(long)]
        config: std::path::PathBuf,
        /// Output dir for latest_park.jpg + park_*.jpg + parks.jsonl (created if missing).
        #[arg(long, default_value = "./park")]
        out: std::path::PathBuf,
        /// On stop, assemble the accumulated park_*.jpg into this mp4 (needs ffmpeg).
        #[arg(long)]
        assemble: Option<std::path::PathBuf>,
        /// Playback frame rate for --assemble.
        #[arg(long, default_value_t = 12)]
        out_fps: u32,
        /// Auto-stop when the print ends: poll a running `bambu serve`'s /api/status for
        /// the print lifecycle (no MQTT from here, so it never conflicts with serve or the
        /// printer's connection). Without it the run ends on --max-seconds / Ctrl-C.
        #[arg(long, value_name = "SERVE_URL")]
        serve: Option<String>,
        /// Auto-stop when the print ends by watching the printer DIRECTLY over MQTT (uses
        /// the selected profile / BAMBU_* env). Alternative to --serve when no serve is
        /// running — the A1 accepts a second MQTT connection, so it won't disrupt one.
        #[arg(long, conflicts_with = "serve")]
        watch_printer: bool,
        /// Detection decode width (tiny grayscale; rarely changed).
        #[arg(long, default_value_t = DECODE_W as u32)]
        width: u32,
        /// Detection decode height.
        #[arg(long, default_value_t = DECODE_H as u32)]
        height: u32,
        /// Stop cleanly after N seconds (default: run until --serve's print-end / Ctrl-C).
        #[arg(long)]
        max_seconds: Option<u64>,
    },
    /// Encode a captured timelapse to mp4 with ffmpeg (must be on PATH). INPUT is
    /// either a directory of frame_*.jpg (the smooth per-layer or plain sampled
    /// frames → an image-sequence timelapse) or a .mjpeg stream file (the plain
    /// stream recording → real video). Output defaults to the input + `.mp4`.
    Encode {
        /// A directory of frame_*.jpg, or a .mjpeg stream file.
        input: std::path::PathBuf,
        /// Output mp4 path (default: the input path with a .mp4 suffix).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Playback frame rate (frames/sec).
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// Keep only every Nth frame to speed it up (1 = keep all).
        #[arg(long, default_value_t = 1)]
        speed: u32,
    },
}

#[derive(Subcommand)]
enum AmsAction {
    /// Resume the AMS after a pause/error (ams_control resume).
    Resume {
        #[arg(long)]
        confirm: bool,
    },
    /// Reset the AMS state (ams_control reset).
    Reset {
        #[arg(long)]
        confirm: bool,
    },
    /// Pause the AMS (ams_control pause).
    Pause {
        #[arg(long)]
        confirm: bool,
    },
    /// Change the loaded filament via the AMS — physically moves filament.
    Change {
        /// Target tray id.
        #[arg(long)]
        tray: u32,
        /// New nozzle temperature (°C) for the target filament.
        #[arg(long)]
        tar_temp: i64,
        /// Current nozzle temperature (°C); defaults to the new temp.
        #[arg(long)]
        curr_temp: Option<i64>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Set a tray's filament profile (material/colour/temps).
    ///
    /// **Device-verified** on an A1 mini AMS Lite: all five fields read back
    /// exactly as written, and the tray's bit in `tray_is_bbl_bits` flips on.
    /// This is how a spool with no RFID — any third-party filament — gets
    /// identified; without it the slot stays material-unknown and filament
    /// checks have nothing to match against.
    ///
    /// The tray reports **every field as null for a few seconds afterwards**.
    /// Reading back too soon shows an apparently empty slot; it repopulates on
    /// its own (null at 3s, correct at 15s in testing). Don't read that gap as
    /// "the write failed" or "the slot is empty".
    SetFilament {
        #[arg(long, default_value_t = 0)]
        ams: u32,
        #[arg(long)]
        tray: u32,
        /// Material, e.g. PLA, PETG.
        #[arg(long = "type")]
        material: String,
        /// Colour as hex RRGGBBAA (alpha usually FF).
        #[arg(long, default_value = "000000FF")]
        color: String,
        /// Min/max nozzle temperature (°C).
        #[arg(long)]
        min: i64,
        #[arg(long)]
        max: i64,
        /// Filament profile id (e.g. GFA00); optional.
        #[arg(long, default_value = "")]
        info_idx: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Set AMS RFID-read options (ams_user_setting).
    Settings {
        #[arg(long, default_value_t = 0)]
        ams: u32,
        /// Read RFID on startup.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        startup_read: bool,
        /// Read RFID on tray insertion.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        tray_read: bool,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum CameraAction {
    /// Grab one JPEG frame and write it to a file.
    Snapshot {
        /// Output file path.
        #[arg(long, default_value = "snapshot.jpg")]
        out: std::path::PathBuf,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum FileAction {
    /// List file names in a directory on the printer.
    Ls {
        #[arg(default_value = "/")]
        dir: String,
    },
    /// Upload a local file to the printer.
    Upload {
        /// Local file to upload.
        local: std::path::PathBuf,
        /// Destination directory on the printer (root by default — the A1 mini
        /// prints from `/`; a file under `/cache` fails the print with 0x0500C010).
        #[arg(long, default_value = "/")]
        dest: String,
    },
    /// Download a file from the printer (e.g. a timelapse video).
    Download {
        /// On-printer path, e.g. /timelapse/video.mp4.
        remote: String,
        /// Local output path (default: the remote file's basename in the CWD).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Delete a file on the printer — irreversible (needs --confirm).
    Rm {
        /// On-printer path to delete.
        remote: String,
        #[arg(long)]
        confirm: bool,
    },
}

/// A CLI error carrying the exit code to return.
#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<ConfigError> for CliError {
    fn from(e: ConfigError) -> Self {
        let code = match e {
            ConfigError::MissingField(_)
            | ConfigError::UnknownProfile(_)
            // A name that isn't defined is the caller's mistake, not a fault:
            // the agent contract is semantic exit codes, so it must read as
            // validation, not a generic failure.
            | ConfigError::NoSuchSequence { .. } => exit::VALIDATION,
            _ => exit::GENERAL,
        };
        CliError::new(code, e.to_string())
    }
}

impl From<ClientError> for CliError {
    fn from(e: ClientError) -> Self {
        let code = match e {
            ClientError::Timeout(_) => exit::VERIFY_TIMEOUT,
            _ => exit::TRANSPORT,
        };
        CliError::new(code, e.to_string())
    }
}

impl From<HmsDbError> for CliError {
    fn from(e: HmsDbError) -> Self {
        CliError::new(exit::VALIDATION, e.to_string())
    }
}

impl From<FtpError> for CliError {
    fn from(e: FtpError) -> Self {
        CliError::new(exit::TRANSPORT, e.to_string())
    }
}

impl From<CameraError> for CliError {
    fn from(e: CameraError) -> Self {
        CliError::new(exit::TRANSPORT, e.to_string())
    }
}

/// Entry point. Parses args, dispatches, and maps errors to exit codes.
pub fn run() -> ExitCode {
    // Pull BAMBU_* from a local .env (without overriding real env vars) so an
    // interactive user need not export them every time.
    config::load_dotenv();
    // With the `license-notice` feature (release builds), add a `--license-notice`
    // flag that prints the embedded third-party notices; otherwise a plain parse.
    #[cfg(feature = "license-notice")]
    let cli = {
        use notalawyer_clap::{ParseExt, include_notice};
        Cli::parse_with_license_notice(include_notice!())
    };
    #[cfg(not(feature = "license-notice"))]
    let cli = Cli::parse();
    match dispatch(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", e.message);
            ExitCode::from(e.code)
        }
    }
}

fn dispatch(cli: &Cli) -> Result<(), CliError> {
    match &cli.command {
        Command::Config { action } => run_config(cli, action),
        Command::Status {
            watch,
            interval,
            timeout,
        } => run_status(cli, *watch, *interval, *timeout),
        Command::Info => run_info(cli),
        Command::Hms => run_hms(cli),
        Command::Job { action } => run_job(cli, action),
        Command::File { action } => run_file(cli, action),
        Command::Camera { action } => run_camera(cli, action),
        Command::Timelapse { action } => run_timelapse(cli, action),
        Command::Ams { action } => run_ams(cli, action),
        Command::Light {
            state,
            node,
            timeout,
        } => run_light(cli, state == "on", node, *timeout),
        Command::Speed { level, timeout } => run_speed(cli, level, *timeout),
        Command::Calibrate { args } => run_calibrate(cli, args),
        Command::Gcode {
            line,
            from_file,
            sequence,
            confirm,
            force,
            dry_run,
            timeout,
            wait,
            wait_timeout,
        } => run_gcode(
            cli,
            GcodeRequest {
                line: line.as_deref(),
                from_file: from_file.as_deref(),
                sequence_name: sequence.as_deref(),
                confirm: *confirm,
                force: *force,
                dry_run: *dry_run,
                timeout_secs: *timeout,
                settle: wait.then(|| Duration::from_secs(*wait_timeout)),
                emit_result: true,
            },
        ),
        Command::Reboot { confirm } => run_reboot(cli, *confirm),
        #[cfg(feature = "server")]
        Command::Serve {
            host,
            port,
            password,
            fake,
            #[cfg(feature = "relay")]
            fake_report,
            interval,
            camera_url,
            cameras_config,
            all_printers,
            slicer_bin,
            slicer_profiles,
            slice_timeout_secs,
            #[cfg(feature = "relay")]
            emulate,
            #[cfg(feature = "relay")]
            emulate_host,
            #[cfg(feature = "relay")]
            emulate_port,
            #[cfg(feature = "relay")]
            emulate_read_only,
            #[cfg(feature = "relay")]
            emulate_ftp_port,
            #[cfg(feature = "relay")]
            emulate_no_ftp,
            #[cfg(feature = "relay")]
            emulate_pasv_ports,
            #[cfg(feature = "relay")]
            emulate_detect_port,
            #[cfg(feature = "relay")]
            emulate_detect_tls_port,
            #[cfg(feature = "relay")]
            emulate_no_detect,
            #[cfg(feature = "relay")]
            emulate_camera,
            #[cfg(feature = "relay")]
            emulate_advertise,
            #[cfg(feature = "relay")]
            emulate_camera_port,
            #[cfg(feature = "relay")]
            emulate_camera_interval,
            #[cfg(feature = "doom")]
            emulate_doom,
            #[cfg(feature = "doom")]
            emulate_doom_engine,
            #[cfg(feature = "doom")]
            emulate_doom_arg,
            #[cfg(feature = "doom")]
            emulate_doom_port,
        } => run_serve(
            cli,
            host,
            *port,
            password.clone(),
            *fake,
            #[cfg(feature = "relay")]
            fake_report.clone(),
            *interval,
            camera_url.clone(),
            cameras_config.clone(),
            *all_printers,
            slicer_bin.clone(),
            slicer_profiles.clone(),
            Duration::from_secs(*slice_timeout_secs),
            #[cfg(feature = "relay")]
            emulate.then(|| crate::server::EmulateOpts {
                host: emulate_host.clone(),
                port: *emulate_port,
                ftp_port: (!emulate_no_ftp).then_some(*emulate_ftp_port),
                pasv_ports: emulate_pasv_ports.clone(),
                detect_port: (!emulate_no_detect).then_some(*emulate_detect_port),
                detect_tls_port: (!emulate_no_detect).then_some(*emulate_detect_tls_port),
                advertise: *emulate_advertise,
                camera: emulate_camera
                    .as_ref()
                    .map(|label| crate::server::EmulateCamera {
                        label: label.clone(),
                        port: *emulate_camera_port,
                        poll: emulate_camera_interval.map(camera_interval),
                    }),
                read_only: *emulate_read_only,
                // `requires_all` on the flag makes the engine path present
                // whenever DOOM is asked for, so this can only be None when
                // DOOM was not asked for.
                #[cfg(feature = "doom")]
                doom: emulate_doom
                    .then(|| emulate_doom_engine.clone())
                    .flatten()
                    .map(|engine| crate::server::DoomOpts {
                        engine,
                        args: emulate_doom_arg.clone(),
                        port: *emulate_doom_port,
                    }),
            }),
        ),
    }
}

fn config_path() -> Result<std::path::PathBuf, CliError> {
    config::default_config_path()
        .ok_or_else(|| CliError::new(exit::GENERAL, "cannot determine config path (no HOME)"))
}

fn run_config(cli: &Cli, action: &ConfigAction) -> Result<(), CliError> {
    let path = config_path()?;
    let mut cfg = Config::load_or_default(&path)?;
    match action {
        ConfigAction::Add {
            ip,
            serial,
            access_code,
            model,
            set_default,
            force,
        } => {
            let name = cli.printer.clone().ok_or_else(|| {
                CliError::new(exit::VALIDATION, "config add needs --printer <name>")
            })?;
            // `add` builds the profile from its flags, so letting it overwrite
            // means every field the flags don't cover is destroyed. Refuse, and
            // point at the command that edits in place; `--force` is the way to
            // say "replace it, I mean it".
            if cfg.printers.contains_key(&name) && !force {
                return Err(CliError::new(
                    exit::VALIDATION,
                    format!(
                        "profile '{name}' already exists — use `config set` to change fields \
                         (it leaves the rest alone), or --force to replace it entirely"
                    ),
                ));
            }
            let profile = Profile {
                ip: ip.clone(),
                serial: serial.clone(),
                model: model.clone(),
                mode: "lan".to_string(),
                access_code: access_code.clone(),
                sequences: Default::default(),
                hooks: Default::default(),
            };
            cfg.printers.insert(name.clone(), profile);
            if *set_default || cfg.default_printer.is_none() {
                cfg.default_printer = Some(name.clone());
            }
            cfg.save(&path)?;
            eprintln!("saved profile '{name}' to {}", path.display());
            Ok(())
        }
        ConfigAction::Set {
            ip,
            serial,
            access_code,
            model,
            set_default,
        } => {
            let name = cli
                .printer
                .clone()
                .or_else(|| cfg.default_printer.clone())
                .ok_or_else(|| {
                    CliError::new(exit::VALIDATION, "config set needs --printer <name>")
                })?;
            let profile = cfg
                .printers
                .get_mut(&name)
                .ok_or_else(|| CliError::from(ConfigError::UnknownProfile(name.clone())))?;
            let mut changed: Vec<&str> = Vec::new();
            for (field, slot, value) in [
                ("ip", &mut profile.ip, ip),
                ("serial", &mut profile.serial, serial),
                ("access_code", &mut profile.access_code, access_code),
                ("model", &mut profile.model, model),
            ] {
                if let Some(v) = value {
                    *slot = v.clone();
                    changed.push(field);
                }
            }
            if *set_default {
                cfg.default_printer = Some(name.clone());
                changed.push("default");
            }
            // Nothing to do is a mistake worth reporting: a typo'd flag would
            // otherwise look like a successful edit.
            if changed.is_empty() {
                return Err(CliError::new(
                    exit::VALIDATION,
                    "config set needs at least one field to change \
                     (--ip / --serial / --access-code / --model / --set-default)",
                ));
            }
            cfg.save(&path)?;
            eprintln!(
                "updated {} on profile '{name}' in {}",
                changed.join(", "),
                path.display()
            );
            Ok(())
        }
        ConfigAction::List => {
            if want_json(cli) {
                let names: Vec<&String> = cfg.printers.keys().collect();
                print_json(&serde_json::json!({
                    "default": cfg.default_printer,
                    "printers": names,
                }));
            } else if cfg.printers.is_empty() {
                eprintln!("no profiles configured");
            } else {
                for name in cfg.printers.keys() {
                    let marker = if cfg.default_printer.as_deref() == Some(name) {
                        " (default)"
                    } else {
                        ""
                    };
                    println!("{name}{marker}");
                }
            }
            Ok(())
        }
        ConfigAction::Show => {
            let name = selected_profile_name(cli, &cfg)?.ok_or_else(|| {
                CliError::new(
                    exit::VALIDATION,
                    "no printer selected: pass --printer or set a default",
                )
            })?;
            let profile = cfg
                .profile(&name)
                .ok_or_else(|| CliError::from(ConfigError::UnknownProfile(name.clone())))?;
            let view = RedactedProfile::from(&name, profile);
            if want_json(cli) {
                print_json(&view);
            } else {
                println!("{view}");
            }
            Ok(())
        }
    }
}

fn run_status(
    cli: &Cli,
    watch: bool,
    interval_secs: Option<u64>,
    timeout_secs: u64,
) -> Result<(), CliError> {
    // `--via-serve`: read the snapshot off a running serve's HTTP API instead of
    // a direct MQTT connect. Branch BEFORE config::resolve — the serve path needs
    // no ip/serial/access_code, only the (optional) display identity.
    #[cfg(feature = "server")]
    if let Some(base) = cli.via_serve.clone() {
        return run_status_via_serve(cli, &base, watch, interval_secs);
    }
    let cfg = Config::load_or_default(&config_path()?)?;
    let profile_name = selected_profile_name(cli, &cfg)?;
    let profile = profile_name.as_deref().and_then(|n| cfg.profile(n));
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    let target = config::resolve(profile, &overrides)?;
    let model = target.model.to_string();

    if watch {
        // Continuous monitor: live updates that do NOT stop at job completion
        // (runs until --timeout or Ctrl-C). Output goes to stdout.
        let client = LanMqttClient::new(target).with_timeout(Duration::from_secs(timeout_secs));
        let interval = interval_secs.map(Duration::from_secs);
        let table = load_hms_table(cli, Some(&client.target().serial))?;
        return watch_to_terminal(
            &client,
            cli,
            (model, profile_name),
            false,
            interval,
            true,
            table,
        );
    }

    let table = load_hms_table(cli, Some(&target.serial))?;
    let state = LanMqttClient::new(target).fetch_snapshot()?;
    let mut status = PrinterStatus::from_state(state.get());
    if let Some(t) = &table {
        status.annotate(t);
    }
    let output = StatusOutput {
        printer: profile_name,
        model,
        status,
    };
    if want_json(cli) {
        print_json(&output);
    } else {
        print_status_human(&output);
    }
    Ok(())
}

/// `bambu status --via-serve <url>`: fetch the snapshot from a running serve and
/// render it through the same `StatusOutput` paths as the MQTT version, so the
/// output is byte-for-byte the same shape. Reads are open, so no credentials are
/// touched — only the display identity (printer name + model) is resolved, and
/// even that is best-effort (it may not match the serve's actual target).
#[cfg(feature = "server")]
fn run_status_via_serve(
    cli: &Cli,
    base: &str,
    watch: bool,
    interval_secs: Option<u64>,
) -> Result<(), CliError> {
    if watch {
        return watch_via_serve(cli, base, interval_secs);
    }
    let (printer, model) = serve_display_identity(cli);
    let table = serve_hms_table(cli)?;
    let mut status = fetch_serve_status(base)?;
    if let Some(t) = &table {
        status.annotate(t);
    }
    let output = StatusOutput {
        printer,
        model,
        status,
    };
    if want_json(cli) {
        print_json(&output);
    } else {
        print_status_human(&output);
    }
    Ok(())
}

/// `status --watch --via-serve`: poll the serve's snapshot on an interval and
/// print a line on every change (same renderer as the MQTT monitor). Continuous —
/// runs until Ctrl-C; a failed poll is a hard transport error (exit 7) rather than
/// silently repainting a stale snapshot. Default cadence 2s (serve's own update
/// rate); `--interval` overrides.
#[cfg(feature = "server")]
fn watch_via_serve(cli: &Cli, base: &str, interval_secs: Option<u64>) -> Result<(), CliError> {
    let interval = Duration::from_secs(interval_secs.unwrap_or(2).max(1));
    let mut last: Option<WatchKey> = None;
    let table = serve_hms_table(cli)?;
    let mut tracker = Tracker::new();
    loop {
        let mut status = fetch_serve_status(base)?;
        if let Some(t) = &table {
            status.annotate(t);
        }
        emit_watch_change(&status, &mut last, cli, true);
        // serve answers with an empty status until its first report; a
        // baseline taken from that would turn the real one into events.
        if status.state().is_some() {
            emit_transitions(&status, &mut tracker, cli, true);
        }
        std::thread::sleep(interval);
    }
}

/// Join a serve base URL with the status path. Trailing slashes on the base are
/// trimmed so `http://h:8088` and `http://h:8088/` both work.
#[cfg(feature = "server")]
fn serve_status_url(base: &str) -> String {
    format!("{}/api/status", base.trim_end_matches('/'))
}

/// GET the serve's `/api/status` and deserialize it into [`PrinterStatus`]. A
/// short timeout keeps this on the "instant read" path; any failure is a
/// transport error (exit 7) — never a silent fall-through to direct MQTT.
#[cfg(feature = "server")]
fn fetch_serve_status(base: &str) -> Result<PrinterStatus, CliError> {
    fetch_serve_status_within(base, Duration::from_secs(5))
}

#[cfg(feature = "server")]
fn fetch_serve_status_within(base: &str, timeout: Duration) -> Result<PrinterStatus, CliError> {
    let url = serve_status_url(base);
    let resp = ureq::AgentBuilder::new()
        .timeout(timeout)
        .build()
        .get(&url)
        .call()
        .map_err(|e| {
            CliError::new(
                exit::TRANSPORT,
                format!("couldn't reach serve at {url}: {e}"),
            )
        })?;
    // ureq is built without its `json` feature (no `into_json`), so read the body
    // and parse with serde_json directly.
    let body = resp.into_string().map_err(|e| {
        CliError::new(
            exit::TRANSPORT,
            format!("couldn't read response from {url}: {e}"),
        )
    })?;
    serde_json::from_str::<PrinterStatus>(&body).map_err(|e| {
        CliError::new(
            exit::TRANSPORT,
            format!("unexpected status response from {url}: {e}"),
        )
    })
}

/// Resolve the printer name + model for display only (no credentials). This must
/// NEVER block the serve read: `--via-serve` exists precisely so a caller without
/// local config can read an open API, so a missing/corrupt config, no `HOME`, or a
/// stale `default_printer` all degrade to best-effort (`None` / `"unknown"`)
/// rather than erroring. The label may not match the serve's actual target — that
/// is accepted, since the serve is the source of truth here.
#[cfg(feature = "server")]
fn serve_display_identity(cli: &Cli) -> (Option<String>, String) {
    let cfg = config_path()
        .ok()
        .map(|p| Config::load_or_default(&p))
        .and_then(Result::ok);
    // The label is just what the caller asked for (or the configured default) — we
    // do NOT require it to exist as a profile, so a stale name can't block the read.
    let printer = cli
        .printer
        .clone()
        .or_else(|| cfg.as_ref().and_then(|c| c.default_printer.clone()));
    let profile = printer
        .as_deref()
        .zip(cfg.as_ref())
        .and_then(|(n, c)| c.profile(n));
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    let model = overrides
        .model
        .or_else(|| profile.map(|p| p.model.clone()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    (printer, model)
}

/// One decoded HMS alert, for output.
/// A table the user named must load. Studio's cache only adds descriptions, so
/// when it is missing or broken the output just goes without them.
fn load_hms_table(cli: &Cli, serial: Option<&str>) -> Result<Option<HmsTable>, CliError> {
    if let Some(path) = &cli.hms_db {
        return Ok(Some(hms_db::load(path, &cli.hms_lang)?.table));
    }
    let Some(path) = serial
        .and_then(|s| hms_db::find_studio_cache(&hms_db::studio_config_roots(), &cli.hms_lang, s))
    else {
        return Ok(None);
    };
    match hms_db::load(&path, &cli.hms_lang) {
        Ok(loaded) => Ok(Some(loaded.table)),
        Err(e) => {
            eprintln!("warning: {e}; continuing without HMS descriptions");
            Ok(None)
        }
    }
}

/// serve does not describe codes yet, so the reader does. Only a table named
/// with --hms-db is used: the local profile may not be the printer serve is
/// watching, and its serial would pick another model's table.
#[cfg(feature = "server")]
fn serve_hms_table(cli: &Cli) -> Result<Option<HmsTable>, CliError> {
    load_hms_table(cli, None)
}

fn watch_hms_table(cli: &Cli) -> Result<Option<HmsTable>, CliError> {
    load_hms_table(cli, Some(&resolve_target(cli)?.serial))
}

fn describe_suffix(descriptions: &[String]) -> String {
    match descriptions {
        [] => String::new(),
        [one] => format!(": {one}"),
        many => format!(": {}", many.join(" / ")),
    }
}

#[derive(Serialize)]
struct HmsView {
    code: String,
    code_hyphen: String,
    severity: u16,
    is_lidar: bool,
    wiki: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    descriptions: Vec<String>,
}

fn run_hms(cli: &Cli) -> Result<(), CliError> {
    let target = resolve_target(cli)?;
    let table = load_hms_table(cli, Some(&target.serial))?;
    let client = LanMqttClient::new(target).with_timeout(Duration::from_secs(10));
    let state = client.fetch_snapshot()?;
    let views: Vec<HmsView> = crate::core::hms::decode_report_hms(state.get())
        .iter()
        .map(|e| HmsView {
            code: e.code_string(),
            code_hyphen: e.code_hyphen(),
            severity: e.severity_raw(),
            is_lidar: e.is_lidar(),
            wiki: e.wiki_url(),
            descriptions: table
                .as_ref()
                .map(|t| t.hms(e).texts().into_iter().map(str::to_string).collect())
                .unwrap_or_default(),
        })
        .collect();

    if want_json(cli) {
        print_json(&views);
    } else if views.is_empty() {
        println!("no active HMS alerts");
    } else {
        for v in &views {
            println!("{}  (severity {})  {}", v.code, v.severity, v.wiki);
            for d in &v.descriptions {
                println!("    {d}");
            }
        }
    }
    Ok(())
}

/// Agent-facing view of the control assessment (degrade-not-wall).
#[derive(Serialize)]
struct ControlView {
    /// `allowed` | `requires_developer_mode` | `newer_firmware_untested` | `refused`.
    status: &'static str,
    /// Whether control is *expected* to work (true for the first three).
    expected_ok: bool,
    /// Human-readable reason, present for warnings/refusals.
    reason: Option<String>,
}

impl ControlView {
    fn from(assessment: ControlAssessment) -> Self {
        let refusal = |r: ControlRefusal| match r {
            ControlRefusal::UnknownModel => "model not in the capability registry",
            ControlRefusal::FirmwareNewerThanKnown => "firmware newer than the registry knows",
            ControlRefusal::DeveloperModeUnavailable => {
                "Developer Mode unavailable on this firmware"
            }
            ControlRefusal::UnknownControlBoundary => {
                "no confirmed control boundary for this model"
            }
        };
        match assessment {
            ControlAssessment::Allowed => ControlView {
                status: "allowed",
                expected_ok: true,
                reason: None,
            },
            ControlAssessment::RequiresDeveloperMode => ControlView {
                status: "requires_developer_mode",
                expected_ok: true,
                reason: Some("control needs LAN-only + Developer Mode enabled".into()),
            },
            ControlAssessment::NewerFirmwareUntested => ControlView {
                status: "newer_firmware_untested",
                expected_ok: true,
                reason: Some(
                    "firmware is newer than the tested range; control is very likely fine but \
                     unverified against this version"
                        .into(),
                ),
            },
            ControlAssessment::Refused(r) => ControlView {
                status: "refused",
                expected_ok: false,
                reason: Some(refusal(r).into()),
            },
        }
    }
}

/// Output of `bambu info`: identity + firmware + resolved capabilities.
#[derive(Serialize)]
struct InfoOutput {
    printer: Option<String>,
    model: String,
    firmware: Option<String>,
    registry_status: &'static str,
    push_mode: Option<&'static str>,
    camera_transport: Option<&'static str>,
    developer_mode: Option<&'static str>,
    control: ControlView,
    modules: Vec<Module>,
}

fn run_info(cli: &Cli) -> Result<(), CliError> {
    let cfg = Config::load_or_default(&config_path()?)?;
    let profile_name = selected_profile_name(cli, &cfg)?;
    let profile = profile_name.as_deref().and_then(|n| cfg.profile(n));
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    let target = config::resolve(profile, &overrides)?;
    let model = target.model.clone();

    let version = connect_client(cli, 10)?.fetch_version()?;

    // Resolve capabilities only when the firmware is known; without it we can
    // still report descriptive facts via a model-only lookup is not possible
    // (resolve needs a firmware), so we fall back to reporting "unknown firmware".
    let registry = capability::default_registry();
    let output = match &version.firmware {
        Some(fw) => {
            let caps = capability::resolve(&registry, &model, fw);
            InfoOutput {
                printer: profile_name,
                model: model.to_string(),
                firmware: Some(fw.to_string()),
                registry_status: registry_status_str(caps.registry_status),
                push_mode: caps.push_mode.map(push_mode_str),
                camera_transport: caps.camera_transport.map(camera_transport_str),
                developer_mode: caps.developer_mode.map(developer_mode_str),
                control: ControlView::from(caps.control_assessment()),
                modules: version.modules.clone(),
            }
        }
        None => InfoOutput {
            printer: profile_name,
            model: model.to_string(),
            firmware: None,
            registry_status: "unknown_firmware",
            push_mode: None,
            camera_transport: None,
            developer_mode: None,
            control: ControlView {
                status: "unknown",
                expected_ok: false,
                reason: Some("could not read the firmware version (no `ota` module)".into()),
            },
            modules: version.modules.clone(),
        },
    };

    if want_json(cli) {
        print_json(&output);
    } else {
        print_info_human(&output);
    }
    Ok(())
}

fn registry_status_str(s: capability::RegistryStatus) -> &'static str {
    use capability::RegistryStatus::*;
    match s {
        Supported => "supported",
        FirmwareNewerThanKnown => "firmware_newer_than_known",
        UnknownModel => "unknown_model",
    }
}

fn push_mode_str(m: capability::PushMode) -> &'static str {
    match m {
        capability::PushMode::Full => "full",
        capability::PushMode::DeltaOnly => "delta_only",
    }
}

fn camera_transport_str(t: capability::CameraTransport) -> &'static str {
    use capability::CameraTransport::*;
    match t {
        Rtsp322 => "rtsp_322",
        JpegTcp6000 => "jpeg_tcp_6000",
        None => "none",
    }
}

fn developer_mode_str(d: capability::DeveloperMode) -> &'static str {
    match d {
        capability::DeveloperMode::Available => "available",
        capability::DeveloperMode::Unavailable => "unavailable",
    }
}

fn print_info_human(o: &InfoOutput) {
    println!(
        "printer: {} ({})",
        o.printer.as_deref().unwrap_or("-"),
        o.model
    );
    println!("firmware: {}", o.firmware.as_deref().unwrap_or("?"));
    println!("registry: {}", o.registry_status);
    if let Some(p) = o.push_mode {
        println!("push:     {p}");
    }
    if let Some(c) = o.camera_transport {
        println!("camera:   {c}");
    }
    match &o.control.reason {
        Some(r) => println!("control:  {} — {r}", o.control.status),
        None => println!("control:  {}", o.control.status),
    }
    if !o.modules.is_empty() {
        println!("modules:");
        for m in &o.modules {
            let hw = m.hw_ver.as_deref().unwrap_or("-");
            let sw = m.sw_ver.as_deref().unwrap_or("-");
            let prod = m
                .product_name
                .as_deref()
                .map(|p| format!("  {p}"))
                .unwrap_or_default();
            println!("  {:<10} hw {:<9} sw {}{prod}", m.name, hw, sw);
        }
    }
}

/// The report fields whose change triggers a new `watch` progress line.
/// Temperatures are rounded to whole °C so heating/cooling is visible (each 1 °C
/// step prints a line) without spamming on sub-degree jitter.
#[derive(PartialEq)]
struct WatchKey {
    gcode_state: Option<String>,
    stg_cur: Option<i64>,
    mc_percent: Option<i64>,
    layer_num: Option<i64>,
    nozzle: Option<i64>,
    bed: Option<i64>,
    error: Option<i64>,
    hms: Vec<(u32, u32)>,
}

/// The change-trigger fields for `st`. Temperatures round to whole °C so each 1 °C
/// step prints (visible heating/cooling) without sub-degree spam.
fn watch_key(st: &PrinterStatus) -> WatchKey {
    WatchKey {
        gcode_state: st.gcode_state.clone(),
        stg_cur: st.stg_cur,
        mc_percent: st.mc_percent,
        layer_num: st.layer_num,
        nozzle: st.nozzle_temper.map(|v| v.round() as i64),
        bed: st.bed_temper.map(|v| v.round() as i64),
        error: st.error.as_ref().map(|e| e.code),
        hms: st.hms.iter().map(|a| (a.attr, a.raw_code)).collect(),
    }
}

/// One human progress line: `STATE  pct%  layer a/b  N…/… B…/…  ETA…  [stage]  ⚠err  ⚠HMS…`.
fn format_watch_line(st: &PrinterStatus) -> String {
    let stage = match (st.stg_cur, st.stage.as_deref()) {
        (Some(id), Some(name)) if !Stage(id).is_no_stage() => format!("  [{name}]"),
        _ => String::new(),
    };
    let mut err = match &st.error {
        Some(e) => format!("  ⚠ {}{}", e.hex, describe_suffix(&e.descriptions)),
        None => String::new(),
    };
    for a in &st.hms {
        err.push_str(&format!(
            "  ⚠ HMS {}{}",
            a.code_hyphen,
            describe_suffix(&a.descriptions)
        ));
    }
    // Nozzle/bed as current°→target° (target omitted when off/unset).
    let temp = |cur: Option<f64>, tgt: Option<f64>| match cur {
        Some(c) => match tgt.filter(|t| *t > 0.0) {
            Some(t) => format!("{c:.0}/{t:.0}"),
            None => format!("{c:.0}"),
        },
        None => "-".to_string(),
    };
    let eta = match st.remaining_time_min.filter(|m| *m > 0) {
        Some(m) => format!("  ETA {}", fmt_eta(m)),
        None => String::new(),
    };
    format!(
        "{:<8} {:>3}%  layer {}/{}  N{} B{}{eta}{stage}{err}",
        st.gcode_state.as_deref().unwrap_or("?"),
        st.mc_percent.unwrap_or(0),
        st.layer_num.unwrap_or(0),
        st.total_layer_num.unwrap_or(0),
        temp(st.nozzle_temper, st.nozzle_target),
        temp(st.bed_temper, st.bed_target),
    )
}

/// Print a progress line for `st` IFF it changed from `last` (and update `last`).
/// Shared by the MQTT monitor and the serve-polling watch. A continuous monitor's
/// lines ARE its output → stdout (NDJSON under `--json`); a watch-to-completion
/// keeps stdout for its final snapshot, so its progress goes to stderr.
fn emit_watch_change(st: &PrinterStatus, last: &mut Option<WatchKey>, cli: &Cli, continuous: bool) {
    let key = watch_key(st);
    if last.as_ref() == Some(&key) {
        return;
    }
    *last = Some(key);
    if continuous {
        if want_json(cli) {
            if let Ok(j) = serde_json::to_string(st) {
                println!("{j}");
            }
        } else {
            println!("{}", format_watch_line(st));
        }
    } else {
        eprintln!("{}", format_watch_line(st));
    }
}

/// Watch the printer to a terminal state, **or until a device error appears**,
/// printing a progress line (to stderr) on every change. Used by `watch` and by
/// `job start --watch`. A `print_error` mid-job is treated as an anomaly: stop,
/// surface it, and exit non-zero regardless of `exit_status`. `exit_status`
/// additionally makes a FAILED end-state exit non-zero (gh-run-watch style).
fn watch_to_terminal(
    client: &LanMqttClient,
    cli: &Cli,
    (model, profile_name): (String, Option<String>),
    exit_status: bool,
    interval: Option<Duration>,
    continuous: bool,
    table: Option<HmsTable>,
) -> Result<(), CliError> {
    let mut last: Option<WatchKey> = None;
    let annotated = |state: &ReportState| {
        let mut st = PrinterStatus::from_state(state.get());
        if let Some(t) = &table {
            st.annotate(t);
        }
        st
    };
    let mut tracker = Tracker::new();
    let mut on_update = |state: &ReportState| -> WatchStep {
        let st = annotated(state);
        emit_watch_change(&st, &mut last, cli, continuous);
        if state.has_full_snapshot() {
            emit_transitions(&st, &mut tracker, cli, continuous);
        }
        // A continuous monitor never stops on its own (runs until timeout / Ctrl-C).
        if continuous {
            return WatchStep::Continue;
        }
        // A device fault is an anomaly worth stopping for, even mid-RUNNING.
        if st.error.is_some() {
            return WatchStep::Stop;
        }
        match st.state() {
            Some(s) if is_watch_terminal(s) => WatchStep::Stop,
            _ => WatchStep::Continue,
        }
    };

    // status --watch monitors (reconnects, stall timeout); job start --watch
    // watches a job to completion (fail-fast).
    let result = if continuous {
        client.monitor(interval, &mut on_update)
    } else {
        client.watch(interval, &mut on_update)
    };
    let final_state = result?;
    // The monitor's per-change lines were the output; it ends only via its
    // stall window (or Ctrl-C) — nothing more to print, no exit codes.
    if continuous {
        return Ok(());
    }

    conclude_watch(
        cli,
        annotated(&final_state),
        model,
        profile_name,
        exit_status,
    )
}

/// The end of a watch to completion: print the final snapshot, then turn it
/// into the exit code — a device error is 8 whatever `exit_status` says, and
/// `exit_status` makes FAILED a 1.
fn conclude_watch(
    cli: &Cli,
    status: PrinterStatus,
    model: String,
    profile_name: Option<String>,
    exit_status: bool,
) -> Result<(), CliError> {
    let error = status.error.clone();
    let failed = status.state() == Some(GcodeState::Failed);
    let output = StatusOutput {
        printer: profile_name,
        model,
        status,
    };
    if want_json(cli) {
        print_json(&output);
    } else {
        print_status_human(&output);
    }
    if let Some(e) = error {
        return Err(CliError::new(
            exit::DEVICE_REJECTED,
            format!(
                "a device error appeared during the job: {} ({}){}",
                e.hex,
                e.code,
                describe_suffix(&e.descriptions)
            ),
        ));
    }
    if exit_status && failed {
        return Err(CliError::new(
            exit::GENERAL,
            "print ended in a FAILED state",
        ));
    }
    Ok(())
}

/// A line per [`Transition`] since the previous snapshot. They go where the
/// progress lines go; a continuous monitor under `--json` emits them as NDJSON
/// objects with an `event` field, next to the status objects.
fn emit_transitions(st: &PrinterStatus, tracker: &mut Tracker, cli: &Cli, continuous: bool) {
    for t in tracker.observe(st) {
        if continuous && want_json(cli) {
            if let Ok(j) = serde_json::to_string(&t) {
                println!("{j}");
            }
        } else if continuous {
            println!("{}", transition_line(&t));
        } else {
            eprintln!("{}", transition_line(&t));
        }
    }
}

fn transition_line(t: &Transition) -> String {
    let err = |e: &crate::core::status::DeviceError| format!("print_error {}", e.hex);
    match t {
        Transition::Paused { error, hms } => {
            let mut why: Vec<String> = error.iter().map(err).collect();
            why.extend(hms.iter().map(|a| format!("HMS {}", a.code_hyphen)));
            if why.is_empty() {
                "▶ paused".to_string()
            } else {
                format!("▶ paused ({})", why.join(", "))
            }
        }
        Transition::Resumed => "▶ resumed (the printer does not report whether from its screen, \
             a client, or its own retry)"
            .to_string(),
        Transition::ErrorRaised(e) => format!("▶ {} raised", err(e)),
        Transition::ErrorCleared(e) => format!("▶ {} cleared", err(e)),
        Transition::HmsRaised(a) => format!("▶ HMS {} raised", a.code_hyphen),
        Transition::HmsCleared(a) => format!("▶ HMS {} cleared", a.code_hyphen),
    }
}

/// Decides, snapshot by snapshot, how `job watch` goes on. Shared by the MQTT
/// and the `--via-serve` paths.
struct JobWatch {
    through_errors: bool,
    tracker: Tracker,
    last: Option<WatchKey>,
    started: bool,
    /// The printer's state when it turned out no job was running.
    no_job: Option<String>,
}

impl JobWatch {
    fn new(through_errors: bool) -> Self {
        Self {
            through_errors,
            tracker: Tracker::new(),
            last: None,
            started: false,
            no_job: None,
        }
    }

    fn step(&mut self, st: &PrinterStatus, cli: &Cli) -> WatchStep {
        // Deltas can arrive before the full snapshot; judge nothing until the
        // state is known, or a field that has not arrived yet reads as cleared.
        let Some(state) = st.state() else {
            return WatchStep::Continue;
        };
        if !self.started {
            self.started = true;
            if is_watch_terminal(state) {
                self.no_job = st.gcode_state.clone();
                return WatchStep::Stop;
            }
        }
        emit_watch_change(st, &mut self.last, cli, false);
        emit_transitions(st, &mut self.tracker, cli, false);
        if is_watch_terminal(state) || (!self.through_errors && st.error.is_some()) {
            return WatchStep::Stop;
        }
        WatchStep::Continue
    }

    fn conclude(
        self,
        cli: &Cli,
        status: PrinterStatus,
        model: String,
        profile_name: Option<String>,
    ) -> Result<(), CliError> {
        if let Some(state) = self.no_job {
            return Err(CliError::new(
                exit::VALIDATION,
                format!("no job is running (the printer is {state})"),
            ));
        }
        conclude_watch(cli, status, model, profile_name, true)
    }
}

fn annotate(table: &Option<HmsTable>, mut st: PrinterStatus) -> PrinterStatus {
    if let Some(t) = table {
        st.annotate(t);
    }
    st
}

fn run_job_watch(
    cli: &Cli,
    through_errors: bool,
    watch_timeout: Duration,
    stall: Option<Duration>,
    interval: Option<Duration>,
) -> Result<(), CliError> {
    if interval.is_some_and(|i| i.is_zero()) {
        return Err(CliError::new(
            exit::VALIDATION,
            "--interval must be at least 1",
        ));
    }
    let mut job = JobWatch::new(through_errors);
    #[cfg(feature = "server")]
    if let Some(base) = cli.via_serve.clone() {
        if stall.is_some() {
            return Err(CliError::new(
                exit::VALIDATION,
                "--stall-timeout needs a direct connection: serve's status does not say how old it is",
            ));
        }
        // serve's reads are open: no local connection details are needed.
        let (profile_name, model) = serve_display_identity(cli);
        let table = serve_hms_table(cli)?;
        let interval = interval.unwrap_or(Duration::from_secs(2));
        let deadline = std::time::Instant::now() + watch_timeout;
        let gave_up = || {
            CliError::new(
                exit::VERIFY_TIMEOUT,
                format!("gave up after {}s", watch_timeout.as_secs()),
            )
        };
        let status = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(gave_up());
            }
            let mut status =
                match fetch_serve_status_within(&base, left.min(Duration::from_secs(5))) {
                    Ok(s) => s,
                    // A request cut short by the deadline is the deadline, not a
                    // transport failure.
                    Err(_) if std::time::Instant::now() >= deadline => return Err(gave_up()),
                    Err(e) => return Err(e),
                };
            // A status that arrives after the deadline is not taken as the answer.
            if std::time::Instant::now() >= deadline {
                return Err(gave_up());
            }
            if let Some(t) = &table {
                status.annotate(t);
            }
            if matches!(job.step(&status, cli), WatchStep::Stop) {
                break status;
            }
            std::thread::sleep(
                interval.min(deadline.saturating_duration_since(std::time::Instant::now())),
            );
        };
        return job.conclude(cli, status, model, profile_name);
    }
    let (model, profile_name) = watch_identity(cli)?;
    let table = watch_hms_table(cli)?;
    let client = LanMqttClient::new(resolve_target(cli)?).with_timeout(watch_timeout);
    let stall = stall.unwrap_or(Duration::from_secs(120));
    let (state, end) = client.follow(interval, stall, |rs| {
        // Deltas can come before the full answer to the opening pushall; a
        // baseline taken from them would turn fields not sent yet into events.
        if !rs.has_full_snapshot() {
            return WatchStep::Continue;
        }
        job.step(&annotate(&table, PrinterStatus::from_state(rs.get())), cli)
    })?;
    if end == WatchEnd::Stalled {
        return Err(CliError::new(
            exit::VERIFY_TIMEOUT,
            format!("no report from the printer for {}s", stall.as_secs()),
        ));
    }
    job.conclude(
        cli,
        annotate(&table, PrinterStatus::from_state(state.get())),
        model,
        profile_name,
    )
}

/// Resolve `(model string, profile name)` for status/watch output headers,
/// using the same precedence as a connection.
fn watch_identity(cli: &Cli) -> Result<(String, Option<String>), CliError> {
    let cfg = Config::load_or_default(&config_path()?)?;
    let profile_name = selected_profile_name(cli, &cfg)?;
    let profile = profile_name.as_deref().and_then(|n| cfg.profile(n));
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    let target = config::resolve(profile, &overrides)?;
    Ok((target.model.to_string(), profile_name))
}

fn run_light(cli: &Cli, on: bool, node: &str, timeout_secs: u64) -> Result<(), CliError> {
    let node = match node {
        "chamber" => LedNode::ChamberLight,
        "work" => LedNode::WorkLight,
        other => {
            return Err(CliError::new(
                exit::VALIDATION,
                format!("unknown light {other:?}"),
            ));
        }
    };
    let client = connect_client(cli, timeout_secs)?;
    eprintln!(
        "setting {} {} …",
        node.as_str(),
        if on { "on" } else { "off" }
    );
    report_command_outcome(
        cli,
        client.send_and_verify(&ProtoCommand::Led { node, on })?,
    )
}

fn run_speed(cli: &Cli, level: &str, timeout_secs: u64) -> Result<(), CliError> {
    let level = match level {
        "silent" => SpeedLevel::Silent,
        "standard" => SpeedLevel::Standard,
        "sport" => SpeedLevel::Sport,
        "ludicrous" => SpeedLevel::Ludicrous,
        other => {
            return Err(CliError::new(
                exit::VALIDATION,
                format!("unknown speed {other:?}"),
            ));
        }
    };
    let client = connect_client(cli, timeout_secs)?;
    eprintln!(
        "setting print speed to {} (level {}) …",
        level.as_str(),
        level.level()
    );
    report_command_outcome(
        cli,
        client.send_and_verify(&ProtoCommand::PrintSpeed(level))?,
    )
}

fn run_reboot(cli: &Cli, confirm: bool) -> Result<(), CliError> {
    if !confirm {
        return Err(CliError::new(
            exit::CONFIRM_REQUIRED,
            "refusing to reboot without --confirm (the printer will disconnect and restart)",
        ));
    }
    let client = connect_client(cli, 10)?;
    eprintln!("sending reboot …");
    // Reboot tears down the connection, so there is no ACK — fire-and-forget.
    client.send_fire(&ProtoCommand::Reboot)?;
    eprintln!(
        "reboot sent — the printer will disconnect and restart (~1–2 min). \
         No ACK is expected; it may rejoin DHCP on a different IP."
    );
    Ok(())
}

/// A snapshot interval, once it has been checked to be one.
///
/// `Duration::from_secs_f32` panics outright on NaN, infinity, or a negative,
/// and zero would spin the poll loop as fast as the camera will answer. All
/// three arrive straight from the command line, so all three are refused before
/// they reach a `Duration`. Clap has already applied this by the time the value
/// is used, so the conversion below cannot fail.
#[cfg(feature = "relay")]
fn camera_interval(seconds: f32) -> std::time::Duration {
    std::time::Duration::from_secs_f32(seconds)
}

/// Reject an interval clap should never have accepted.
#[cfg(feature = "relay")]
fn parse_camera_interval(raw: &str) -> Result<f32, String> {
    let seconds: f32 = raw
        .parse()
        .map_err(|_| format!("{raw:?} is not a number of seconds"))?;
    if !seconds.is_finite() {
        return Err(format!("{raw:?} is not a finite number of seconds"));
    }
    // Zero and negative fail for different reasons, and a message that names
    // the wrong one sends the reader looking in the wrong place.
    if seconds == 0.0 {
        return Err(
            "an interval of zero would poll the camera without pausing between \
                    requests; give a positive number of seconds"
                .to_string(),
        );
    }
    if seconds < 0.0 {
        return Err(format!(
            "an interval cannot be negative; {seconds} describes no waiting at all"
        ));
    }
    // Finite and positive is not the same as representable: `1e30` passes both
    // checks and still panics on the way into a `Duration`.
    std::time::Duration::try_from_secs_f32(seconds)
        .map_err(|_| format!("an interval of {seconds} seconds is longer than time itself"))?;
    Ok(seconds)
}

#[cfg(feature = "server")]
#[allow(clippy::too_many_arguments)]
fn run_serve(
    cli: &Cli,
    host: &str,
    port: u16,
    password: Option<String>,
    fake: bool,
    #[cfg(feature = "relay")] fake_report: Option<std::path::PathBuf>,
    interval: Option<u64>,
    camera_url: Vec<String>,
    cameras_config: Option<std::path::PathBuf>,
    all_printers: bool,
    slicer_bin: Option<std::path::PathBuf>,
    slicer_profiles: Option<std::path::PathBuf>,
    slice_timeout: Duration,
    #[cfg(feature = "relay")] emulate: Option<crate::server::EmulateOpts>,
) -> Result<(), CliError> {
    // Live mode needs a connection target; fake mode doesn't touch the printer.
    // Zero would reach `tokio::time::interval`, which panics on a zero period
    // — and only the background producer would die, leaving a server up with
    // nothing behind it. Refuse it where it can still be explained.
    if interval == Some(0) {
        return Err(CliError::new(
            exit::VALIDATION,
            "--interval must be at least 1 second",
        ));
    }
    // `--fake` alone needs no target — the dashboard gets a ramping fake and
    // nothing is served on the wire. `--fake --emulate` does need one, because
    // the emulated printer has to be *some* printer: the serial names its topics
    // and its certificate, and the access code is what clients authenticate
    // with. Nothing is connected to; only the identity is borrowed.
    #[cfg(feature = "relay")]
    if let Some(path) = fake_report {
        // Read here, before anything is bound, so a capture that cannot be used
        // is refused while there is still somebody to tell. Deeper in it would
        // be a panic in a detached task: the listeners would come up and serve
        // a printer whose producer had already died.
        crate::server::synthetic::load_capture(&path)
            .map_err(|e| CliError::new(exit::VALIDATION, e))?;
    }
    // The synthetic printer's inventory is one captured A1 mini: its modules,
    // its firmware, its product name. Detect advertises whatever `--model` says,
    // so any other model would have a client told one thing on port 3000 and
    // another by `get_version` — and reading A1 capabilities for a machine it
    // was told is a P1S. Refused rather than quietly overridden, because the
    // way to add a model here is a capture of that model, not a string.
    #[cfg(feature = "relay")]
    if fake
        && emulate.is_some()
        && let Some(model) = cli.model.as_deref()
        && model != "a1mini"
    {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "--fake --emulate can only be an a1mini (asked for {model}): the \
                 synthetic printer answers `get_version` from a captured A1 mini, \
                 and advertising a different model would contradict it"
            ),
        ));
    }
    #[cfg(feature = "relay")]
    let targets = if fake {
        emulate
            .is_some()
            .then(|| synthetic_identity(cli))
            .into_iter()
            .collect()
    } else {
        serve_targets(cli, all_printers)?
    };
    #[cfg(not(feature = "relay"))]
    let targets = if fake {
        Vec::new()
    } else {
        serve_targets(cli, all_printers)?
    };
    // Parse each `--camera-url` entry (`label=url` or a bare `url`), then any from
    // `--cameras-config` (which can also carry a stream URL + park tuning). The running
    // index gives stable sequential auto-labels (external 1, external 2, …) across both.
    let mut external_cameras: Vec<crate::server::ExternalCamera> = Vec::new();
    for e in camera_url
        .iter()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty())
    {
        if let Some(c) = crate::server::ExternalCamera::parse(e, external_cameras.len()) {
            external_cameras.push(c);
        }
    }
    if let Some(path) = &cameras_config {
        for seed in load_seed_cameras(path)? {
            let i = external_cameras.len();
            // Parse the one tuning object two ways: ParkTuning strictly (a partial tuning is
            // a loud validation error, as before), SelectTuning best-effort (its select knobs
            // may be absent in a park-only config → no clean smooth assemble for this camera).
            let (park, select) = match &seed.park_tuning {
                None => (None, None),
                Some(v) => {
                    let park: ParkTuning = serde_json::from_value(v.clone()).map_err(|e| {
                        CliError::new(
                            exit::VALIDATION,
                            format!("invalid park_tuning in --cameras-config: {e}"),
                        )
                    })?;
                    let select = serde_json::from_value(v.clone()).ok();
                    (Some(park), select)
                }
            };
            external_cameras.push(
                crate::server::ExternalCamera::new(seed.label, seed.url, seed.stream_url, i)
                    .with_park_tuning(park)
                    .with_select_tuning(select),
            );
        }
    }
    let opts = crate::server::ServeOpts {
        host: host.to_string(),
        port,
        password,
        fake,
        interval: interval.map(Duration::from_secs),
        external_cameras,
        slicer_bin,
        slicer_profiles,
        slice_timeout,
        #[cfg(feature = "relay")]
        emulate,
    };
    crate::server::serve(targets, opts).map_err(|e| CliError::new(exit::GENERAL, e.to_string()))
}

/// The printers `serve` should stand up, in order — the first is the default.
///
/// Without `--all-printers` this is the one printer the usual resolution picks,
/// so `bambu serve` is unchanged. With it, every configured profile is served,
/// starting with the selected/default one so the unprefixed `/api/...` paths
/// keep reaching the printer they always did.
#[cfg(feature = "server")]
fn serve_targets(cli: &Cli, all: bool) -> Result<Vec<crate::server::ServeTarget>, CliError> {
    let path = config::default_config_path()
        .ok_or_else(|| CliError::new(exit::VALIDATION, "no config path (set $HOME)"))?;
    let cfg = Config::load_or_default(&path)?;
    let selected = selected_profile_name(cli, &cfg)?;
    let dir = path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    if !all {
        let hook = match selected.as_deref().and_then(|n| cfg.profile(n)) {
            Some(p) => {
                pre_print_hook_spec(&flag_overrides(cli).over(Overrides::from_env()), p, &dir)?
            }
            // An env-only target has no profile, so it has no hook either.
            None => None,
        };
        return Ok(vec![crate::server::ServeTarget {
            // An env-only target has no profile name; call it what the flag
            // would have. This is an API path segment, not a lookup key.
            name: selected.unwrap_or_else(|| "printer".to_string()),
            target: resolve_target(cli)?,
            hook,
        }]);
    }
    all_serve_targets(
        &cfg,
        selected,
        &flag_overrides(cli).over(Overrides::from_env()),
        &dir,
    )
}

/// Whether the connection this invocation will actually use belongs to a
/// different machine than `profile` describes.
///
/// A macro's coordinates describe what is bolted to ONE printer. The connection
/// is resolved separately, with flags and `BAMBU_*` winning over the profile, so
/// a default of printer A plus a `BAMBU_IP` for printer B would send A's
/// plate-changer motion to B — which has no such accessory. Refuse rather than
/// reconcile: there is no sensible way to guess which machine the caller meant.
fn target_mismatch(overrides: &Overrides, profile: &Profile) -> Option<String> {
    [
        ("ip", &overrides.ip, &profile.ip),
        ("serial", &overrides.serial, &profile.serial),
    ]
    .into_iter()
    .find_map(|(what, over, mine)| match over {
        Some(v) if v != mine => Some(format!("{what}={v} was given (the profile's is {mine})")),
        _ => None,
    })
}

/// Resolve a profile's `pre_print` hook into something `serve` can run.
///
/// Checked here, at startup, rather than when a print is about to begin: a hook
/// naming a sequence that doesn't exist, or a file that doesn't parse, should be
/// a message when you start the server — not a refused print an hour later with
/// the plate already ejected.
#[cfg(feature = "server")]
fn pre_print_hook_spec(
    overrides: &Overrides,
    profile: &Profile,
    config_dir: &std::path::Path,
) -> Result<Option<crate::server::PrePrint>, CliError> {
    let Some(name) = profile.hooks.pre_print.clone() else {
        return Ok(None);
    };
    // Same rule as `--sequence`: a hook is a macro for one machine, and serving
    // an overridden target would fire it at a printer that has no changer.
    if let Some(mismatch) = target_mismatch(overrides, profile) {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "pre-print hook {name:?} belongs to this profile but {mismatch} — a hook \
                 describes one machine's hardware and must not be run against another. Serve \
                 that printer, or drop the override"
            ),
        ));
    }
    let raw = profile.sequence(&name)?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let spec = crate::server::PrePrint {
        path: config::resolve_sequence_path(raw, config_dir, home.as_deref()),
        settle: profile.hooks.pre_print_timeout(),
        name,
    };
    spec.vet_now().map_err(|e| {
        CliError::new(
            exit::VALIDATION,
            format!("pre-print hook {:?}: {e}", spec.name),
        )
    })?;
    Ok(Some(spec))
}

/// The `--all-printers` half, with the config and overrides already resolved.
///
/// Split out because this is the part with the decisions in it — which printer
/// leads, what an override means, what an empty config means — and none of them
/// need a filesystem or a printer to check.
#[cfg(feature = "server")]
fn all_serve_targets(
    cfg: &Config,
    selected: Option<String>,
    overrides: &Overrides,
    config_dir: &std::path::Path,
) -> Result<Vec<crate::server::ServeTarget>, CliError> {
    // A connection override describes ONE machine. Applying `--ip` to every
    // profile would point them all at the same address; ignoring it silently
    // would be worse. Refuse, as the sequence lookup does for the same reason.
    if let Some(what) = [
        ("--ip / BAMBU_IP", overrides.ip.is_some()),
        ("--serial / BAMBU_SERIAL", overrides.serial.is_some()),
        (
            "--access-code / BAMBU_ACCESS_CODE",
            overrides.access_code.is_some(),
        ),
        ("--model / BAMBU_MODEL", overrides.model.is_some()),
    ]
    .into_iter()
    .find_map(|(name, set)| set.then_some(name))
    {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "--all-printers serves every configured profile, so {what} has no single machine \
                 to apply to — drop it, or drop --all-printers to serve just one"
            ),
        ));
    }
    if cfg.printers.is_empty() {
        return Err(CliError::new(
            exit::VALIDATION,
            "--all-printers needs configured printers (see `bambu config add`)",
        ));
    }
    // Default first: it is the one the unprefixed paths reach, and putting any
    // other printer there would silently move every existing caller to a
    // different machine.
    let mut names: Vec<String> = cfg.printers.keys().cloned().collect();
    if let Some(first) = selected {
        names.retain(|n| *n != first);
        names.insert(0, first);
    }
    names
        .into_iter()
        .map(|name| {
            let profile = cfg
                .profile(&name)
                .ok_or_else(|| CliError::from(ConfigError::UnknownProfile(name.clone())))?;
            let target =
                config::resolve(Some(profile), &Overrides::default()).map_err(CliError::from)?;
            // Overrides are already refused above, so this can only pass — but
            // the rule lives in one place, not two.
            let hook = pre_print_hook_spec(overrides, profile, config_dir)?;
            Ok(crate::server::ServeTarget { name, target, hook })
        })
        .collect()
}

/// The identity a synthetic printer presents under `--fake --emulate`.
///
/// Taken from `--serial` / `--access-code` when given, so a test can pick its
/// own; otherwise obviously-fake constants, printed at startup so nobody has to
/// guess what to point a client at. These are not the "no baked defaults" kind
/// of constant — nothing physical depends on them, and a fake printer with no
/// name would just be harder to connect to.
#[cfg(feature = "relay")]
fn synthetic_identity(cli: &Cli) -> crate::server::ServeTarget {
    let serial = cli
        .serial
        .clone()
        .unwrap_or_else(|| "SYNTHETIC000000".to_string());
    let access_code = cli
        .access_code
        .clone()
        .unwrap_or_else(|| "00000000".to_string());
    eprintln!("synthetic printer identity: serial {serial}, access code {access_code}");
    crate::server::ServeTarget {
        name: "synthetic".to_string(),
        // A synthetic identity has no profile, so there is nothing to hook.
        hook: None,
        target: crate::config::ResolvedTarget {
            ip: "127.0.0.1".to_string(),
            serial,
            access_code,
            model: crate::core::model::Model::from_config_str(
                cli.model.as_deref().unwrap_or("a1mini"),
            ),
            mqtt_port: crate::config::DEFAULT_MQTT_PORT,
            ftps_port: crate::config::DEFAULT_FTPS_PORT,
            detect_port: crate::config::DEFAULT_DETECT_PORT,
            camera_port: crate::config::DEFAULT_CAMERA_PORT,
        },
    }
}

/// One entry of a `--cameras-config` JSON file — the same shape as `/api/camera/config`,
/// plus an optional `park_tuning` (validated by serde: no baked defaults).
#[cfg(feature = "server")]
#[derive(serde::Deserialize)]
struct SeedCamera {
    #[serde(default)]
    label: Option<String>,
    url: String,
    #[serde(default)]
    stream_url: Option<String>,
    /// Raw tuning object; parsed below into ParkTuning (strict) AND SelectTuning
    /// (best-effort — its extra select knobs may be absent in a park-only config).
    #[serde(default)]
    park_tuning: Option<serde_json::Value>,
}

/// Read `--cameras-config`: a JSON array of [`SeedCamera`]. A read/parse failure (incl. a
/// partial park_tuning) is a clean validation error rather than a silent skip.
#[cfg(feature = "server")]
fn load_seed_cameras(path: &std::path::Path) -> Result<Vec<SeedCamera>, CliError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| CliError::new(exit::VALIDATION, format!("reading {}: {e}", path.display())))?;
    serde_json::from_str(&raw).map_err(|e| {
        CliError::new(
            exit::VALIDATION,
            format!("invalid --cameras-config {}: {e}", path.display()),
        )
    })
}

/// Turn `--sequence <name>` into the file it names, via the selected profile.
///
/// Sequences hang off a printer profile, so an env-only connection (`BAMBU_*`
/// with no config) has nowhere to look them up. That is a supported way to
/// connect, so say what to do about it rather than reporting a bare lookup
/// failure — `--from-file` still works there.
fn resolve_named_sequence(cli: &Cli, name: &str) -> Result<String, CliError> {
    let path = config::default_config_path()
        .ok_or_else(|| CliError::new(exit::VALIDATION, "no config path (set $HOME)"))?;
    let cfg = Config::load_or_default(&path)?;
    let profile_name = cli
        .printer
        .clone()
        .or_else(|| cfg.default_printer.clone())
        .ok_or_else(|| {
            CliError::new(
                exit::VALIDATION,
                "--sequence needs a printer profile (sequences are defined per \
                 printer); pass --printer <name> or set a default. With an \
                 env-only connection, use --from-file",
            )
        })?;
    let profile = cfg
        .printers
        .get(&profile_name)
        .ok_or_else(|| CliError::from(ConfigError::UnknownProfile(profile_name.clone())))?;
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    if let Some(mismatch) = target_mismatch(&overrides, profile) {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "--sequence {name:?} belongs to profile '{profile_name}' but {mismatch} — a \
                 sequence describes one machine's hardware and must not be sent to another. \
                 Select that printer, or use --from-file"
            ),
        ));
    }
    let raw = profile.sequence(name)?;
    let config_dir = path.parent().unwrap_or(Path::new("."));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    Ok(
        config::resolve_sequence_path(raw, config_dir, home.as_deref())
            .to_string_lossy()
            .into_owned(),
    )
}

/// Run the profile's `pre_print` hook, if it has one.
///
/// Fired after everything that can refuse the print (validation, idle check,
/// upload) and immediately before the start command: a swap that ejects the
/// last plate must not happen for a print that then fails to start.
///
/// Returns only once the sequence's motion has been **observed to finish** (see
/// `core::settle`). An ACK is not enough: measured on an A1 mini, the last ACK
/// lands ~1 s in while the machine keeps moving for another minute, and a print
/// start does not queue behind it — it begins immediately, mid-swap.
///
/// Skipped entirely on `--dry-run` — nothing is sent — but the plan says it
/// would run, so the motion is never a surprise.
fn run_pre_print_hook(cli: &Cli, skip: bool) -> Result<(), CliError> {
    let Some((name, settle)) = pre_print_hook(cli)? else {
        return Ok(());
    };
    if skip {
        eprintln!("skipping pre-print sequence {name:?} (--no-hooks)");
        return Ok(());
    }
    eprintln!("running pre-print sequence {name:?} …");
    run_gcode(
        cli,
        GcodeRequest {
            line: None,
            from_file: None,
            sequence_name: Some(&name),
            confirm: true, // the print's own --confirm covers this
            force: false,
            dry_run: false,
            timeout_secs: 30,
            settle: Some(settle),
            // The caller prints the job-start result. A hook that also printed
            // its own would put two JSON documents on stdout under --json, which
            // is not a document any parser accepts.
            emit_result: false,
        },
    )
    .map_err(|e| {
        CliError::new(
            e.code,
            format!(
                "pre-print sequence {name:?} failed, print not started: {}",
                e.message
            ),
        )
    })
}

/// Say that the `pre_print` hook would move hardware, so `--dry-run` doesn't
/// under-report what `--confirm` would do.
///
/// Gated on `no_hooks` for the same reason it exists: the plan has to match the
/// run it is previewing, and with `--no-hooks` that run sends nothing.
fn disclose_pre_print_hook(cli: &Cli, no_hooks: bool) -> Result<(), CliError> {
    if no_hooks {
        return Ok(());
    }
    if let Some(h) = pre_print_hook_name(cli)? {
        // Resolved, not just named: a hook pointing at a sequence that doesn't
        // exist fails the moment --confirm runs it, and a preview that reported
        // it as runnable would send the operator to the printer expecting a
        // swap. Config-only, so the plan stays offline.
        resolve_named_sequence(cli, &h)
            .map_err(|e| CliError::new(e.code, format!("pre-print hook {h:?}: {}", e.message)))?;
        eprintln!("note: pre-print sequence {h:?} would run first");
    }
    Ok(())
}

/// The `pre_print` hook's sequence name for the selected profile, if any.
/// `None` when there is no config, no profile, or no hook — all ordinary.
fn pre_print_hook_name(cli: &Cli) -> Result<Option<String>, CliError> {
    Ok(pre_print_hook(cli)?.map(|(name, _)| name))
}

/// The `pre_print` hook's sequence name and how long its motion may take.
fn pre_print_hook(cli: &Cli) -> Result<Option<(String, Duration)>, CliError> {
    let Some(path) = config::default_config_path() else {
        return Ok(None);
    };
    let cfg = Config::load_or_default(&path)?;
    // `selected_profile_name`, not a silent lookup: a `--printer` that names
    // nothing is an error, and swallowing it here would make `--dry-run` succeed
    // reporting no hook while `--confirm` fails profile validation. An env-only
    // target legitimately has no profile and still returns None.
    let Some(profile) =
        selected_profile_name(cli, &cfg)?.and_then(|n| cfg.printers.get(&n).cloned())
    else {
        return Ok(None);
    };
    Ok(profile
        .hooks
        .pre_print
        .clone()
        .map(|name| (name, profile.hooks.pre_print_timeout())))
}

/// What to send and how, resolved from the `gcode` flags. The three sources are
/// mutually exclusive at the clap level; this carries whichever was given.
struct GcodeRequest<'a> {
    line: Option<&'a str>,
    from_file: Option<&'a str>,
    sequence_name: Option<&'a str>,
    confirm: bool,
    force: bool,
    dry_run: bool,
    timeout_secs: u64,
    /// Wait for the motion to physically finish before returning, bounded by
    /// this. `None` returns at the last ACK, with the machine possibly moving.
    settle: Option<Duration>,
    /// Whether to write the run's result to stdout. `false` for a hook, whose
    /// caller owns the output contract.
    emit_result: bool,
}

fn run_gcode(cli: &Cli, req: GcodeRequest<'_>) -> Result<(), CliError> {
    let GcodeRequest {
        line,
        from_file,
        sequence_name,
        confirm,
        force,
        dry_run,
        timeout_secs,
        settle,
        emit_result,
    } = req;
    // A named sequence is just a path the profile knows — resolve it here and
    // the rest is the --from-file path unchanged.
    let resolved = match sequence_name {
        Some(name) => Some(resolve_named_sequence(cli, name)?),
        None => None,
    };
    let from_file = from_file.map(str::to_string).or(resolved);

    let steps = match (line, from_file.as_deref()) {
        (Some(l), None) => vec![sequence::Step {
            line_no: 1,
            gcode: l.to_string(),
        }],
        (None, Some(path)) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| CliError::new(exit::VALIDATION, format!("reading {path}: {e}")))?;
            let steps = sequence::parse(&text);
            if steps.is_empty() {
                return Err(CliError::new(
                    exit::VALIDATION,
                    format!("{path} has no G-code to send (only comments/blank lines)"),
                ));
            }
            steps
        }
        _ => {
            return Err(CliError::new(
                exit::VALIDATION,
                "give a G-code line, --from-file, or --sequence",
            ));
        }
    };
    let from_file = from_file.as_deref();

    // Static safety guard: block recognised-dangerous lines (over-limit temps,
    // cold extrusion) unless explicitly overridden with --force. A sequence is
    // vetted as a whole so every problem is visible before it starts moving.
    if !force {
        let bad = sequence::vet(&steps, &TempLimits::default());
        if !bad.is_empty() {
            let detail = bad
                .iter()
                .map(|u| format!("line {}: {} ({})", u.step.line_no, u.step.gcode, u.reason))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(CliError::new(
                exit::VALIDATION,
                format!("refusing unsafe G-code: {detail}"),
            ));
        }
    }

    if dry_run {
        print_gcode_plan(cli, from_file, &steps);
        return Ok(());
    }
    if !confirm {
        return Err(CliError::new(
            exit::CONFIRM_REQUIRED,
            "refusing to send a control command without --confirm (try --dry-run first)",
        ));
    }

    let client = connect_client(cli, timeout_secs)?;
    match from_file {
        None => {
            // Not silently ignored: a caller that asked to wait for the motion
            // and got the ACK instead would draw exactly the wrong conclusion.
            if settle.is_some() {
                return Err(CliError::new(
                    exit::VALIDATION,
                    "waiting for the motion to finish is only implemented for \
                     --from-file / --sequence runs",
                ));
            }
            eprintln!("sending gcode_line {:?} …", steps[0].gcode);
            // NOT "took effect": a G-code line has no observable effect to
            // confirm (see `core::verify`), so the ACK is the whole verdict and
            // a move is still travelling when this prints. Only the wording
            // changes — the JSON verdict stays what every other command emits.
            report_command_outcome_as(
                cli,
                client.send_and_verify(&ProtoCommand::GcodeLine(steps[0].gcode.clone()))?,
                GCODE_ACCEPTED_NOTE,
                false, // a G-code line has no observable effect (core::verify)
            )
        }
        Some(source) => run_gcode_sequence(cli, &client, source, &steps, settle, emit_result),
    }
}

/// Show what `gcode` would send, without sending it. Human-readable by default,
/// JSON only with `--json` (the output contract).
fn print_gcode_plan(cli: &Cli, from_file: Option<&str>, steps: &[sequence::Step]) {
    let total = steps.len();
    if want_json(cli) {
        print_json(&serde_json::json!({
            "source": from_file.map_or("argument", |p| p),
            "steps": steps.iter().map(|s| serde_json::json!({
                "line": s.line_no, "gcode": s.gcode,
            })).collect::<Vec<_>>(),
            "count": total,
        }));
        return;
    }
    match from_file {
        // The whole plan, because a sequence is confirmed as a unit — this is
        // the operator's one chance to read it before anything moves.
        Some(path) => {
            eprintln!("dry run — {total} steps from {path}:");
            for (i, s) in steps.iter().enumerate() {
                eprintln!("  [{}/{}] line {}: {}", i + 1, total, s.line_no, s.gcode);
            }
        }
        None => eprintln!("dry run — would send gcode_line {:?}", steps[0].gcode),
    }
    eprintln!("(nothing sent; re-run with --confirm to send)");
}

/// Send a `--from-file` sequence over one connection and report it as **one**
/// result.
///
/// Every way this can stop — the printer rejecting a line, a line going
/// unverified, the connection dropping — names the step and the source line it
/// stopped on, because the machine is left mid-motion and "which line was that?"
/// is the first thing the operator needs.
fn run_gcode_sequence(
    cli: &Cli,
    client: &LanMqttClient,
    source: &str,
    steps: &[sequence::Step],
    settle: Option<Duration>,
    emit_result: bool,
) -> Result<(), CliError> {
    let total = steps.len();
    let commands = steps
        .iter()
        .map(|s| ProtoCommand::GcodeLine(s.gcode.clone()))
        .collect::<Vec<_>>();
    // The step being published, so a transport failure can name it too — it
    // never gets an outcome to be found in. Still `None` means the connection
    // never came up and nothing was sent, which is not "stopped at step 1".
    let at = std::cell::Cell::new(None);
    if settle.is_some() {
        eprintln!("(will wait for the motion to finish before returning)");
    }
    let run = client
        .send_sequence(
            &commands,
            |i| {
                at.set(Some(i));
                let s = &steps[i];
                eprintln!("[{}/{}] line {}: {}", i + 1, total, s.line_no, s.gcode);
            },
            settle,
        )
        .map_err(|e| {
            let e: CliError = e.into();
            match at.get() {
                None => e,
                Some(i) => CliError::new(
                    e.code,
                    format!(
                        "stopped at {}: {}",
                        sequence::step_context(i, total, &steps[i]),
                        e.message
                    ),
                ),
            }
        })?;

    let SequenceRun { outcomes, settled } = run;

    // One result for the run: a verdict printed per step would be several
    // adjacent JSON objects, which is not a document any parser accepts. A hook
    // emits nothing at all — its caller owns stdout.
    let report = sequence::Report::new(source, steps, &outcomes, settled.clone());
    if emit_result {
        if want_json(cli) {
            print_json(&report);
        } else {
            // Same word as the JSON's `verified`, always: the count means one
            // thing, and only the caveat after it differs. Saying "run" here and
            // "verified" there would put the two contracts back out of step.
            eprintln!(
                "{}/{} steps verified — {}",
                report.verified,
                report.total,
                if report.confirms == "settled" {
                    GCODE_SETTLED_NOTE
                } else {
                    GCODE_MOTION_NOTE
                }
            );
        }
    }
    // A rejection or a verify timeout is the *common* mid-sequence failure, so
    // it carries the step context just like a dropped connection does.
    if let Some((i, e)) = outcomes
        .iter()
        .enumerate()
        .find_map(|(i, o)| command_outcome_error(o).map(|e| (i, e)))
    {
        return Err(CliError::new(
            e.code,
            format!(
                "stopped at {}: {}",
                sequence::step_context(i, total, &steps[i]),
                e.message
            ),
        ));
    }
    // Every line ran, but the machine may not have stopped. Reported after the
    // per-step errors because a run that died at step 3 is better described by
    // the step that failed than by the wait that never got its chance.
    match &settled {
        None | Some(SettleOutcome::Settled) => Ok(()),
        Some(o) => Err(CliError::new(
            match o {
                // Not a transport timeout: the printer answered fine, it just
                // hadn't finished moving.
                SettleOutcome::TimedOut { .. } => exit::VERIFY_TIMEOUT,
                SettleOutcome::Interrupted { .. } => exit::PRINTER_BUSY,
                SettleOutcome::NotSent { .. } => exit::DEVICE_REJECTED,
                // Not a rejection: the printer never answered, which is what
                // the verify-timeout code means everywhere else.
                SettleOutcome::NotConfirmed { .. } => exit::VERIFY_TIMEOUT,
                // The run already failed; its step error is reported above.
                SettleOutcome::NotReached => exit::GENERAL,
                // Nothing was wrong with the printer — the sequence and the
                // wait cannot coexist as written.
                SettleOutcome::NoSentinel { .. } => exit::VALIDATION,
                SettleOutcome::Settled => unreachable!("handled above"),
            },
            format!(
                // A takeover found before the first publish sends nothing at
                // all, and "sequence sent, but …" would have the operator
                // looking for a half-driven machine that doesn't exist.
                "{}: {}",
                if report.verified == 0 && report.total > 0 {
                    "sequence not started"
                } else {
                    "sequence sent, but"
                },
                o.failure().expect("non-Settled always has a reason")
            ),
        )),
    }
}

fn run_file(cli: &Cli, action: &FileAction) -> Result<(), CliError> {
    let ftps = FtpsClient::new(resolve_target(cli)?);
    match action {
        FileAction::Ls { dir } => {
            let names = ftps.list(dir)?;
            if want_json(cli) {
                print_json(&names);
            } else {
                for name in &names {
                    println!("{name}");
                }
            }
            Ok(())
        }
        FileAction::Upload { local, dest } => {
            let filename = local
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| CliError::new(exit::VALIDATION, "invalid local file name"))?;
            let remote = format!("{}/{filename}", dest.trim_end_matches('/'));
            let n = ftps.upload(local, &remote)?;
            eprintln!("uploaded {n} bytes to {remote}");
            Ok(())
        }
        FileAction::Download { remote, out } => {
            let local = match out {
                Some(p) => p.clone(),
                None => std::path::Path::new(remote)
                    .file_name()
                    .map(std::path::PathBuf::from)
                    .ok_or_else(|| {
                        CliError::new(
                            exit::VALIDATION,
                            format!("cannot derive an output name from {remote:?}; pass --out"),
                        )
                    })?,
            };
            let n = ftps.download(remote, &local)?;
            eprintln!("downloaded {n} bytes to {}", local.display());
            if want_json(cli) {
                print_json(&serde_json::json!({
                    "path": local.to_string_lossy(),
                    "bytes": n,
                }));
            } else {
                // The file path is the result (never the file's bytes).
                println!("{}", local.display());
            }
            Ok(())
        }
        FileAction::Rm { remote, confirm } => {
            if !*confirm {
                return Err(CliError::new(
                    exit::CONFIRM_REQUIRED,
                    "refusing to delete a file without --confirm",
                ));
            }
            ftps.delete(remote)?;
            eprintln!("deleted {remote}");
            if want_json(cli) {
                print_json(&serde_json::json!({ "deleted": true, "remote": remote }));
            }
            Ok(())
        }
    }
}

fn run_job(cli: &Cli, action: &JobAction) -> Result<(), CliError> {
    match action {
        JobAction::Start {
            file,
            upload,
            dest,
            overwrite,
            plate,
            ams_map,
            bed_type,
            timelapse,
            dry_run,
            confirm,
            no_hooks,
            expect_md5,
            expect_plate,
            watch,
            watch_timeout,
            interval,
        } => {
            // --upload (FILE is a local path → upload then start) is a distinct
            // enough flow to live on its own; the shared core::start builder keeps
            // the command logic from duplicating.
            if *upload {
                if expect_md5.is_some() || expect_plate.is_some() {
                    return Err(CliError::new(
                        exit::VALIDATION,
                        "--expect-md5 / --expect-plate don't apply with --upload \
                         (you're providing the local file; its md5 is used directly)",
                    ));
                }
                return run_job_start_upload(
                    cli,
                    file,
                    *plate,
                    dest.as_deref(),
                    *overwrite,
                    ams_map.as_deref(),
                    bed_type,
                    *timelapse,
                    *dry_run,
                    *confirm,
                    *no_hooks,
                    *watch,
                    *watch_timeout,
                    *interval,
                );
            }
            let is_3mf = file.to_ascii_lowercase().ends_with(".3mf");
            // The expect-guards are 3mf-only (raw .gcode has no plate/md5 metadata):
            // reject them on a .gcode rather than silently ignore.
            if !is_3mf && (expect_md5.is_some() || expect_plate.is_some()) {
                return Err(CliError::new(
                    exit::VALIDATION,
                    "--expect-md5 / --expect-plate only apply to .3mf files",
                ));
            }
            let mut cmd =
                build_start_command(file, *plate, ams_map.as_deref(), bed_type, *timelapse)?;

            // The AMS mapping (if any), for validation + dry-run preview.
            let ams_mapping: Option<Vec<i32>> = match &cmd {
                ProtoCommand::ProjectFile(pf) if pf.use_ams => Some(pf.ams_mapping.clone()),
                _ => None,
            };
            // Tray-range is cheap and needs no inspection — fail fast on EVERY
            // path (even a plain confirm or an unreachable printer). The
            // filament-count match needs the 3mf, so it runs below once inspected.
            if let Some(m) = &ams_mapping {
                validate_ams_map(m, None)?;
            }

            // When an expect-guard is given, inspecting the on-printer file is
            // MANDATORY (the caller asked us to verify) and a mismatch is fatal.
            // A bare --dry-run inspects BEST-EFFORT (enrich the plan if the
            // printer is reachable, else show the payload alone). A plain start
            // doesn't inspect at all — that path stays fast and unchanged.
            let has_expect = expect_md5.is_some() || expect_plate.is_some();
            let mut inspection: Option<PlateInspection> = None;
            // For a best-effort dry-run, remember why inspection failed so the
            // plan can say so explicitly (never a silent/ambiguous null).
            let mut inspect_error: Option<String> = None;
            if is_3mf && (has_expect || ams_mapping.is_some() || *dry_run) {
                let mandatory = has_expect || ams_mapping.is_some();
                match inspect_remote_plate(cli, file, *plate) {
                    Ok(insp) => {
                        project::verify_expectations(
                            &insp,
                            *plate,
                            expect_md5.as_deref(),
                            *expect_plate,
                        )
                        .map_err(|e| CliError::new(exit::VALIDATION, e.to_string()))?;
                        // Filament-count check now that we know the plate's
                        // filaments. On a real start a mismatch is fatal (exit 3);
                        // on --dry-run it's downgraded to a warning so the plan
                        // (which also flags it) still prints for the agent to fix.
                        if let Some(m) = &ams_mapping {
                            match validate_ams_map(m, Some(&insp.filament_ids)) {
                                Ok(warns) => {
                                    for w in warns {
                                        eprintln!("warning: {w}");
                                    }
                                }
                                Err(e) if *dry_run => eprintln!("warning: {}", e.message),
                                Err(e) => return Err(e),
                            }
                        }
                        // The wire mapping is expanded by `core::start::build_command`
                        // (shared with the server), so rebuild now that we have the
                        // inspection it needs.
                        cmd = build_start_command_with(
                            file,
                            *plate,
                            ams_map.as_deref(),
                            bed_type,
                            *timelapse,
                            Some(&insp),
                        )?;
                        inspection = Some(insp);
                    }
                    // Inspection is mandatory when an expect-guard or an AMS
                    // mapping needs the filament count; only best-effort for a
                    // bare dry-run.
                    Err(e) if mandatory => return Err(e),
                    Err(e) => {
                        eprintln!(
                            "note: could not inspect the on-printer file ({}); \
                             showing the payload only",
                            e.message
                        );
                        inspect_error = Some(e.message);
                    }
                }
            }

            if *dry_run {
                disclose_pre_print_hook(cli, *no_hooks)?;
                // Real plan: the resolved payload + what the on-printer file holds.
                print_json(&start_plan_json(
                    &cmd,
                    file,
                    inspection.as_ref(),
                    inspect_error.as_deref(),
                    ams_mapping.as_deref(),
                    *timelapse,
                    InspectedFrom::OnPrinter,
                ));
                return Ok(());
            }
            if !*confirm {
                return Err(CliError::new(
                    exit::CONFIRM_REQUIRED,
                    "refusing to start a print without --confirm (try --dry-run first)",
                ));
            }
            // Load the code table before anything moves: an explicit --hms-db
            // that cannot be read must stop the command, not the watch after it.
            let table = if *watch { watch_hms_table(cli)? } else { None };
            ensure_idle(cli)?;
            run_pre_print_hook(cli, *no_hooks)?;
            let client = connect_client(cli, 30)?;
            eprintln!("starting print: {file}");
            let outcome = client.send_and_verify(&cmd)?;
            // Only keep watching if the print actually started; otherwise the
            // verdict (rejected/unverified) is the result.
            if *watch && outcome == CommandOutcome::Verified {
                eprintln!("print started; watching for completion / anomalies …");
                let (model, profile_name) = watch_identity(cli)?;
                let watcher = connect_client(cli, *watch_timeout)?;
                let watch_interval = interval.map(Duration::from_secs);
                watch_to_terminal(
                    &watcher,
                    cli,
                    (model, profile_name),
                    true,
                    watch_interval,
                    false,
                    table,
                )
            } else {
                report_command_outcome(cli, outcome)
            }
        }
        JobAction::Watch {
            through_errors,
            watch_timeout,
            stall_timeout,
            interval,
        } => run_job_watch(
            cli,
            *through_errors,
            Duration::from_secs(*watch_timeout),
            stall_timeout.map(Duration::from_secs),
            interval.map(Duration::from_secs),
        ),
        JobAction::Pause { confirm } => job_control(cli, ProtoCommand::Pause, *confirm),
        JobAction::Resume { confirm } => job_control(cli, ProtoCommand::Resume, *confirm),
        JobAction::Stop { confirm } => job_control(cli, ProtoCommand::Stop, *confirm),
        JobAction::ClearError { confirm } => {
            job_control(cli, ProtoCommand::CleanPrintError, *confirm)
        }
    }
}

/// `bambu job start --upload <local>`: FTPS-upload a local file, then start the
/// print from its on-printer path. The command — including the plate-gcode md5,
/// read from the LOCAL bytes so the printer verifies what we just sent — is built
/// by the shared `core::start` builder (the same one the serve uses).
#[allow(clippy::too_many_arguments)]
fn run_job_start_upload(
    cli: &Cli,
    local: &str,
    plate: u32,
    dest: Option<&str>,
    overwrite: bool,
    ams_map: Option<&str>,
    bed_type: &str,
    timelapse: bool,
    dry_run: bool,
    confirm: bool,
    no_hooks: bool,
    watch: bool,
    watch_timeout: u64,
    interval: Option<u64>,
) -> Result<(), CliError> {
    let local_path = std::path::Path::new(local);
    let basename = local_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| CliError::new(exit::VALIDATION, format!("invalid local file: {local:?}")))?;
    let is_3mf = basename.to_ascii_lowercase().ends_with(".3mf");
    // Default to the printer root: the A1 mini prints from `/`; an uploaded file
    // under `/cache` fails the print start with 0x0500C010 (verified on-device).
    let remote = match dest {
        Some(d) => d.to_string(),
        None => format!("/{basename}"),
    };
    // The command type (project_file vs gcode_file) is derived from the REMOTE
    // path, but inspection/md5 come from the LOCAL file — a --dest that flips the
    // .3mf-ness would start the wrong command type for the bytes we uploaded.
    if remote.to_ascii_lowercase().ends_with(".3mf") != is_3mf {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "--dest {remote:?} must keep {basename:?}'s type (both .3mf, or both raw .gcode)"
            ),
        ));
    }

    // Parse + range-check the AMS map up front (no I/O — fail fast).
    let parsed_ams: Option<Vec<i32>> = match (is_3mf, ams_map) {
        (true, Some(m)) => Some(parse_ams_map(m)?),
        _ => None,
    };
    if let Some(m) = &parsed_ams {
        validate_ams_map(m, None)?;
    }

    // Inspect the LOCAL bytes (the file we're about to upload) for the md5 the
    // printer will verify, plus the filament count for the AMS-map check.
    let inspection: Option<PlateInspection> = if is_3mf {
        let bytes = std::fs::read(local_path)
            .map_err(|e| CliError::new(exit::VALIDATION, format!("reading {local}: {e}")))?;
        let insp = project::inspect_plate(&bytes, plate)
            .map_err(|e| CliError::new(exit::VALIDATION, format!("3mf inspection: {e}")))?;
        if let Some(m) = &parsed_ams {
            for w in validate_ams_map(m, Some(&insp.filament_ids))? {
                eprintln!("warning: {w}");
            }
        }
        Some(insp)
    } else {
        None
    };

    // Build the wire command for the REMOTE path, stamping in the local md5.
    // The builder expands the AMS map onto the project's filament indices using
    // the inspection (see `start::expand_ams_map`) — what the caller passes is
    // per USED filament.
    let params = PrintStartParams {
        file: remote.clone(),
        plate,
        use_ams: parsed_ams.is_some(),
        ams_map: parsed_ams.clone().unwrap_or_default(),
        bed_type: bed_type.to_string(),
        timelapse,
    };
    let cmd = start::build_command(&params, inspection.as_ref());

    if dry_run {
        disclose_pre_print_hook(cli, no_hooks)?;
        // Plan: the resolved command + what would be uploaded where (nothing is sent).
        let mut plan = start_plan_json(
            &cmd,
            &remote,
            inspection.as_ref(),
            None,
            parsed_ams.as_deref(),
            timelapse,
            // This path inspects the LOCAL bytes — nothing is downloaded.
            InspectedFrom::LocalUpload,
        );
        plan["upload"] =
            serde_json::json!({ "local": local, "remote": remote, "overwrite": overwrite });
        print_json(&plan);
        return Ok(());
    }
    if !confirm {
        return Err(CliError::new(
            exit::CONFIRM_REQUIRED,
            "refusing to upload + start without --confirm (try --dry-run first)",
        ));
    }
    // Before the first printer I/O: an unreadable explicit --hms-db must not
    // leave an uploaded (or overwritten) file behind a command that then stops.
    let table = if watch { watch_hms_table(cli)? } else { None };
    ensure_idle(cli)?;

    // Upload (guarding an accidental clobber), then start from the remote path.
    let ftps = FtpsClient::new(resolve_target(cli)?);
    if !overwrite && remote_file_exists(&ftps, &remote) {
        return Err(CliError::new(
            exit::VALIDATION,
            format!("{remote} already exists on the printer (pass --overwrite to replace it)"),
        ));
    }
    let n = ftps.upload(local_path, &remote)?;
    eprintln!("uploaded {n} bytes to {remote}");

    // Re-check: the upload above can take minutes, and the hook moves hardware.
    // A job started from the printer's screen (or another client) in that window
    // would otherwise be driven into by a plate swap.
    ensure_idle(cli)?;
    run_pre_print_hook(cli, no_hooks)?;
    let client = connect_client(cli, 30)?;
    eprintln!("starting print: {remote}");
    let outcome = client.send_and_verify(&cmd)?;
    if watch && outcome == CommandOutcome::Verified {
        eprintln!("print started; watching for completion / anomalies …");
        let (model, profile_name) = watch_identity(cli)?;
        let watcher = connect_client(cli, watch_timeout)?;
        watch_to_terminal(
            &watcher,
            cli,
            (model, profile_name),
            true,
            interval.map(Duration::from_secs),
            false,
            table,
        )
    } else {
        report_command_outcome(cli, outcome)
    }
}

/// Best-effort "does `remote` already exist?" (list its parent dir, match the
/// basename). A listing failure (dir absent, transport blip) is treated as "no":
/// a flaky stat shouldn't block an upload, and the upload itself surfaces real
/// transport errors.
fn remote_file_exists(ftps: &FtpsClient, remote: &str) -> bool {
    let (dir, name) = match remote.rsplit_once('/') {
        Some((d, n)) => (if d.is_empty() { "/" } else { d }, n),
        None => ("/", remote),
    };
    ftps.list(dir)
        .map(|names| names.iter().any(|e| e.rsplit('/').next() == Some(name)))
        .unwrap_or(false)
}

/// Build the start command, choosing project_file (.3mf) or gcode_file (.gcode).
fn build_start_command(
    file: &str,
    plate: u32,
    ams_map: Option<&str>,
    bed_type: &str,
    timelapse: bool,
) -> Result<ProtoCommand, CliError> {
    build_start_command_with(file, plate, ams_map, bed_type, timelapse, None)
}

/// As [`build_start_command`], with an inspection when we have one. The shared
/// core builder needs it to expand the AMS map onto the project's filament
/// indices, so a plate whose filament isn't the project's first one maps right.
fn build_start_command_with(
    file: &str,
    plate: u32,
    ams_map: Option<&str>,
    bed_type: &str,
    timelapse: bool,
    inspection: Option<&PlateInspection>,
) -> Result<ProtoCommand, CliError> {
    // AMS mapping only applies to a .3mf; parse it (the one CLI-fallible bit) and
    // hand the resolved params to the shared core builder.
    let is_3mf = file.to_ascii_lowercase().ends_with(".3mf");
    let (use_ams, parsed_map) = match (is_3mf, ams_map) {
        (true, Some(map)) => (true, parse_ams_map(map)?),
        _ => (false, Vec::new()),
    };
    let params = PrintStartParams {
        file: file.to_string(),
        plate,
        use_ams,
        ams_map: parsed_map,
        bed_type: bed_type.to_string(),
        timelapse,
    };
    Ok(start::build_command(&params, inspection))
}

fn parse_ams_map(map: &str) -> Result<Vec<i32>, CliError> {
    map.split(',')
        .map(|s| s.trim().parse::<i32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| CliError::new(exit::VALIDATION, format!("invalid --ams-map: {map:?}")))
}

/// Validate a parsed `--ams-map`. Tray range is **always** checked (needs only
/// the mapping); the length is checked only when `filament_ids` is known, which
/// means inspecting the on-printer 3mf first. A wrong mapping is the AMS
/// footgun the plan calls out — refuse (exit 3) rather than mis-print. Returns
/// warnings (non-fatal advisories) for the caller to surface.
fn validate_ams_map(
    mapping: &[i32],
    filament_ids: Option<&[usize]>,
) -> Result<Vec<String>, CliError> {
    // Range: A1 AMS Lite has trays 0..=3; -1 = external spool.
    for (i, &v) in mapping.iter().enumerate() {
        if !(-1..=3).contains(&v) {
            return Err(CliError::new(
                exit::VALIDATION,
                format!(
                    "--ams-map[{i}]={v} is out of range (AMS trays are 0..3, or -1 for the \
                     external spool)"
                ),
            ));
        }
    }
    // Judged against `filament_ids`, which is what the mapping is expanded onto
    // — NOT against `filament_colors`, which this used to use. They are usually
    // the same length, but `filament_ids` is parsed all-or-nothing, so a plate
    // with a malformed one keeps its colours and loses its ids: the old check
    // passed and the map then went to the printer unexpanded, choosing the
    // wrong material. Shared with the server so there is one rule, not two.
    if let Some(ids) = filament_ids
        && let Err(why) = crate::core::start::ams_map_fits(mapping, ids)
    {
        return Err(CliError::new(exit::VALIDATION, format!("--ams-map {why}")));
    }
    let mut warnings = Vec::new();
    if mapping.iter().filter(|&&v| v == -1).count() > 1 {
        warnings.push(
            "more than one filament is mapped to the external spool (-1); only one filament can \
             physically feed from it — verify this is intended"
                .to_string(),
        );
    }
    Ok(warnings)
}

/// Build the dry-run `ams_mapping_preview`: one entry per plate filament, pairing
/// its colour (the device-confirmed count source) with the tray it's mapped to.
fn ams_mapping_preview(colors: &[String], mapping: &[i32]) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = mapping
        .iter()
        .enumerate()
        .map(|(i, &tray)| {
            let source = if tray == -1 {
                "external spool".to_string()
            } else {
                format!("AMS tray {tray}")
            };
            serde_json::json!({
                "filament": i,
                "color": colors.get(i),
                "tray": tray,
                "source": source,
            })
        })
        .collect();
    serde_json::Value::Array(entries)
}

/// Download the on-printer `.3mf` to a temp file and inspect the given plate.
/// The temp file is always removed (success or error). A download failure maps
/// to exit 7 (transport), a parse/missing-plate to exit 3 (validation).
fn inspect_remote_plate(
    cli: &Cli,
    on_printer_path: &str,
    plate: u32,
) -> Result<PlateInspection, CliError> {
    let ftps = FtpsClient::new(resolve_target(cli)?);
    // Download into a freshly-created, randomly-named temp DIR (O_EXCL): an
    // attacker can't pre-create/symlink a path they can't predict, and the dir
    // (with the downloaded file and its `.part`) is RAII-removed on every exit
    // path — normal, `?`-error, or panic. Avoids the classic /tmp symlink/TOCTOU.
    let dir = tempfile::Builder::new()
        .prefix("bambu-inspect-")
        .tempdir()
        .map_err(|e| CliError::new(exit::GENERAL, format!("creating temp dir: {e}")))?;
    let tmp = dir.path().join("inspect.3mf");
    ftps.download(on_printer_path, &tmp)?; // FtpError -> exit 7
    let bytes = std::fs::read(&tmp)
        .map_err(|e| CliError::new(exit::GENERAL, format!("reading downloaded 3mf: {e}")))?;
    project::inspect_plate(&bytes, plate)
        .map_err(|e| CliError::new(exit::VALIDATION, format!("3mf inspection: {e}")))
    // `dir` drops here (or at any `?` above) -> the temp dir is removed.
}

/// Where the inspected bytes came from — the plan states this, so it must not
/// be guessed. Reading it as "downloaded" when it was the local file (or the
/// reverse) is exactly the confusion the plan exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectedFrom {
    /// Downloaded from the printer: what will actually print.
    OnPrinter,
    /// The local file about to be uploaded (`--upload`) — the bytes we send.
    LocalUpload,
}

impl InspectedFrom {
    fn label(self) -> &'static str {
        match self {
            Self::OnPrinter => "on-printer file (downloaded for inspection)",
            Self::LocalUpload => "local file (the bytes about to be uploaded)",
        }
    }
}

/// Build the `--dry-run` plan: the exact command payload plus what the
/// inspected file actually contains (so an agent can read the md5/plate and
/// pass them back as `--expect-md5`/`--expect-plate`). `inspected_from` says
/// WHICH copy those came from — see [`InspectedFrom`].
fn start_plan_json(
    cmd: &ProtoCommand,
    file: &str,
    inspection: Option<&PlateInspection>,
    inspect_error: Option<&str>,
    ams_mapping: Option<&[i32]>,
    timelapse_armed: bool,
    inspected_from: InspectedFrom,
) -> serde_json::Value {
    let inspection_json = match (inspection, inspect_error) {
        // Inspected the on-printer file successfully.
        (Some(i), _) => {
            let mut warnings: Vec<String> = Vec::new();
            if !i.sidecar_matches {
                warnings.push(
                    "the file's own .gcode.md5 sidecar disagrees with the computed md5; \
                     using the computed value"
                        .to_string(),
                );
            }
            // Arming timelapse on a plate WITHOUT the per-layer park blocks won't park the
            // head — no clean/object-only timelapse. Call it out before --confirm.
            if timelapse_armed && !i.has_timelapse_blocks {
                warnings.push(
                    "--timelapse is set, but this plate has no per-layer park moves; \
                     the head won't park (no clean object-only timelapse)"
                        .to_string(),
                );
            }
            // Pair each filament with the tray it'll draw from, so the mapping can
            // be eyeballed before --confirm (the plan's mandatory AMS preview).
            let ams_preview = ams_mapping.map(|m| ams_mapping_preview(&i.filament_colors, m));
            if let Some(m) = ams_mapping
                && m.len() != i.filament_colors.len()
            {
                warnings.push(format!(
                    "--ams-map has {} entries but the plate has {} filament(s)",
                    m.len(),
                    i.filament_colors.len()
                ));
            }
            serde_json::json!({
                "inspected": true,
                "file": file,
                "plate": i.plate,
                "gcode_md5": i.gcode_md5,
                "sidecar_md5": i.sidecar_md5,
                "sidecar_matches": i.sidecar_matches,
                "bed_type": i.bed_type,
                "filament_colors": i.filament_colors,
                // Whether the sliced gcode injects the per-layer timelapse park (the
                // precondition for a clean/object-only timelapse — it still only runs if
                // timelapse is armed at print start with --timelapse).
                "has_timelapse_blocks": i.has_timelapse_blocks,
                "ams_mapping_preview": ams_preview,
                "source": inspected_from.label(),
                "warnings": warnings,
            })
        }
        // Best-effort inspection was attempted but failed — say so explicitly,
        // so an agent reading stdout never mistakes "couldn't check" for "fine".
        (None, Some(err)) => serde_json::json!({
            "inspected": false,
            "error": err,
        }),
        // No inspection applies (raw .gcode has no plate/md5 metadata).
        (None, None) => serde_json::Value::Null,
    };
    serde_json::json!({
        "command": cmd.to_payload("1"),
        "inspection": inspection_json,
    })
}

/// Refuse to start a print unless the printer is idle (a key safety guard).
fn ensure_idle(cli: &Cli) -> Result<(), CliError> {
    let state = connect_client(cli, 10)?.fetch_snapshot()?;
    match PrinterStatus::from_state(state.get()).state() {
        None | Some(GcodeState::Idle) | Some(GcodeState::Finish) | Some(GcodeState::Failed) => {
            Ok(())
        }
        Some(busy) => Err(CliError::new(
            exit::PRINTER_BUSY,
            format!("printer is busy ({busy:?}); refusing to start a print"),
        )),
    }
}

/// The trailing caveat for an AMS command's "sending …" line: empty when the
/// command is device-verified, otherwise the spec-derived warning.
///
/// Split out so the classification is testable without a printer — it is the
/// claim this distinction rests on, and a new AMS variant silently inheriting
/// the wrong side of it would mislead in exactly the direction that matters.
fn spec_caveat(cmd: &ProtoCommand) -> &'static str {
    match cmd {
        // Verified on a real A1 mini AMS Lite: every field reads back as written.
        ProtoCommand::AmsFilamentSetting(_) => "",
        _ => " (this AMS command is [spec]; the ACK confirms acceptance)",
    }
}

fn run_ams(cli: &Cli, action: &AmsAction) -> Result<(), CliError> {
    // Helper: a plain control command gated on --confirm (ACK-verified).
    let control =
        |cli: &Cli, cmd: ProtoCommand, confirm: bool, what: &str| -> Result<(), CliError> {
            if !confirm {
                return Err(CliError::new(
                    exit::CONFIRM_REQUIRED,
                    format!("{what} needs --confirm"),
                ));
            }
            let client = connect_client(cli, 15)?;
            eprintln!("{what} …{}", spec_caveat(&cmd));
            report_command_outcome(cli, client.send_and_verify(&cmd)?)
        };
    match action {
        AmsAction::Resume { confirm } => control(
            cli,
            ProtoCommand::AmsControl(AmsControl::Resume),
            *confirm,
            "ams resume",
        ),
        AmsAction::Reset { confirm } => control(
            cli,
            ProtoCommand::AmsControl(AmsControl::Reset),
            *confirm,
            "ams reset",
        ),
        AmsAction::Pause { confirm } => control(
            cli,
            ProtoCommand::AmsControl(AmsControl::Pause),
            *confirm,
            "ams pause",
        ),
        AmsAction::Change {
            tray,
            tar_temp,
            curr_temp,
            dry_run,
            confirm,
        } => {
            // Guard the nozzle temps the same way the raw-gcode guard does, so an
            // AMS change can't command an unsafe temperature.
            let max = TempLimits::default().max_nozzle as i64;
            let curr = curr_temp.unwrap_or(*tar_temp);
            for (label, t) in [("--tar-temp", *tar_temp), ("--curr-temp", curr)] {
                if t < 0 || t > max {
                    return Err(CliError::new(
                        exit::VALIDATION,
                        format!("{label} {t}°C is out of range (0..={max})"),
                    ));
                }
            }
            let cmd = ProtoCommand::AmsChangeFilament {
                target: *tray,
                curr_temp: curr,
                tar_temp: *tar_temp,
            };
            if *dry_run {
                print_json(&cmd.to_payload("1"));
                return Ok(());
            }
            if !*confirm {
                return Err(CliError::new(
                    exit::CONFIRM_REQUIRED,
                    "ams change physically moves filament; needs --confirm (try --dry-run first)",
                ));
            }
            // A filament change is a physical operation — only when idle.
            ensure_idle(cli)?;
            let client = connect_client(cli, 30)?;
            eprintln!(
                "changing filament to tray {tray} … [spec, untested on this unit] — \
                 the ACK confirms acceptance; watch `bambu status` for the physical change"
            );
            report_command_outcome(cli, client.send_and_verify(&cmd)?)
        }
        AmsAction::SetFilament {
            ams,
            tray,
            material,
            color,
            min,
            max,
            info_idx,
            dry_run,
            confirm,
        } => {
            // Validate the user input before building the command.
            if min > max {
                return Err(CliError::new(
                    exit::VALIDATION,
                    format!("--min {min} must be <= --max {max}"),
                ));
            }
            let limit = TempLimits::default().max_nozzle as i64;
            if *min < 0 || *max > limit {
                return Err(CliError::new(
                    exit::VALIDATION,
                    format!("nozzle temps must be within 0..={limit}°C"),
                ));
            }
            if color.len() != 8 || !color.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(CliError::new(
                    exit::VALIDATION,
                    format!("--color must be 8 hex digits RRGGBBAA (got {color:?})"),
                ));
            }
            let cmd = ProtoCommand::AmsFilamentSetting(Box::new(AmsFilamentSetting {
                ams_id: *ams,
                tray_id: *tray,
                tray_info_idx: info_idx.clone(),
                tray_color: color.clone(),
                nozzle_temp_min: *min,
                nozzle_temp_max: *max,
                tray_type: material.clone(),
            }));
            if *dry_run {
                print_json(&cmd.to_payload("1"));
                return Ok(());
            }
            control(cli, cmd, *confirm, "ams set-filament")
        }
        AmsAction::Settings {
            ams,
            startup_read,
            tray_read,
            confirm,
        } => control(
            cli,
            ProtoCommand::AmsUserSetting {
                ams_id: *ams,
                startup_read: *startup_read,
                tray_read: *tray_read,
            },
            *confirm,
            "ams settings",
        ),
    }
}

fn run_calibrate(cli: &Cli, args: &CalibrateArgs) -> Result<(), CliError> {
    // No routine flag → run them all (the default), matching the dashboard picker.
    let none_picked = !(args.bed_level || args.vibration || args.motor_noise);
    let bed_level = args.bed_level || none_picked;
    let vibration = args.vibration || none_picked;
    let motor_noise = args.motor_noise || none_picked;
    let cmd = ProtoCommand::Calibration {
        bed_level,
        vibration,
        motor_noise,
    };
    let what = describe_calibration(bed_level, vibration, motor_noise);

    if args.dry_run {
        // Human-readable by default; JSON only with --json (matches the contract).
        if want_json(cli) {
            print_json(&serde_json::json!({
                "plan": {
                    "bed_level": bed_level,
                    "vibration": vibration,
                    "motor_noise": motor_noise,
                    "what": what,
                },
                "payload": cmd.to_payload("1"),
            }));
        } else {
            eprintln!("dry run — would run calibration: {what}");
            eprintln!("(nothing sent; re-run with --confirm to start)");
        }
        return Ok(());
    }
    if !args.confirm {
        return Err(CliError::new(
            exit::CONFIRM_REQUIRED,
            "calibration moves the hardware; needs --confirm (try --dry-run first)",
        ));
    }
    let table = if args.watch {
        watch_hms_table(cli)?
    } else {
        None
    };
    ensure_idle(cli)?;
    let client = connect_client(cli, 20)?;
    eprintln!("starting calibration: {what} …");
    let outcome = client.send_and_verify(&cmd)?;
    // With --watch, follow the report to completion (like `job start --watch`);
    // otherwise the accept/verify verdict is the result.
    if args.watch && outcome == CommandOutcome::Verified {
        eprintln!("calibration started; watching until it finishes …");
        let (model, profile_name) = watch_identity(cli)?;
        let watcher = connect_client(cli, args.watch_timeout)?;
        let watch_interval = args.interval.map(Duration::from_secs);
        watch_to_terminal(
            &watcher,
            cli,
            (model, profile_name),
            false,
            watch_interval,
            false,
            table,
        )
    } else {
        report_command_outcome(cli, outcome)
    }
}

/// A human label for the calibration steps that are enabled.
fn describe_calibration(bed_level: bool, vibration: bool, motor_noise: bool) -> String {
    let mut parts = Vec::new();
    if bed_level {
        parts.push("bed level");
    }
    if vibration {
        parts.push("vibration");
    }
    if motor_noise {
        parts.push("motor noise");
    }
    if parts.is_empty() {
        "nothing".to_string()
    } else {
        parts.join(" + ")
    }
}

fn job_control(cli: &Cli, cmd: ProtoCommand, confirm: bool) -> Result<(), CliError> {
    if !confirm {
        return Err(CliError::new(
            exit::CONFIRM_REQUIRED,
            "this control command needs --confirm",
        ));
    }
    let client = connect_client(cli, 15)?;
    report_command_outcome(cli, client.send_and_verify(&cmd)?)
}

fn run_camera(cli: &Cli, action: &CameraAction) -> Result<(), CliError> {
    match action {
        CameraAction::Snapshot { out, timeout } => {
            let camera =
                CameraClient::new(resolve_target(cli)?).with_timeout(Duration::from_secs(*timeout));
            let jpeg = camera.snapshot()?;
            std::fs::write(out, &jpeg).map_err(|e| {
                CliError::new(exit::GENERAL, format!("write {}: {e}", out.display()))
            })?;
            eprintln!("wrote {} bytes", jpeg.len());
            if want_json(cli) {
                print_json(&serde_json::json!({
                    "path": out.to_string_lossy(),
                    "bytes": jpeg.len(),
                }));
            } else {
                // The file path is the result (never inline image bytes).
                println!("{}", out.display());
            }
            Ok(())
        }
    }
}

fn run_timelapse(cli: &Cli, action: &TimelapseAction) -> Result<(), CliError> {
    match action {
        TimelapseAction::Enable { timeout } => {
            timelapse_set(cli, TimelapseControl::Enable, *timeout)
        }
        TimelapseAction::Disable { timeout } => {
            timelapse_set(cli, TimelapseControl::Disable, *timeout)
        }
        TimelapseAction::List => {
            let names = FtpsClient::new(resolve_target(cli)?).list("/timelapse")?;
            if want_json(cli) {
                print_json(&names);
            } else if names.is_empty() {
                println!("no timelapse files on the printer");
            } else {
                for n in &names {
                    println!("{n}");
                }
            }
            Ok(())
        }
        TimelapseAction::Get { name, out } => {
            // Accept either a bare file name or a full on-printer path.
            let remote = if name.starts_with('/') {
                name.clone()
            } else {
                format!("/timelapse/{name}")
            };
            let local = match out {
                Some(p) => p.clone(),
                None => std::path::Path::new(&remote)
                    .file_name()
                    .map(std::path::PathBuf::from)
                    .ok_or_else(|| {
                        CliError::new(exit::VALIDATION, "cannot derive an output name; pass --out")
                    })?,
            };
            let n = FtpsClient::new(resolve_target(cli)?).download(&remote, &local)?;
            eprintln!("downloaded {n} bytes to {}", local.display());
            if want_json(cli) {
                print_json(&serde_json::json!({
                    "path": local.to_string_lossy(),
                    "bytes": n,
                }));
            } else {
                println!("{}", local.display());
            }
            Ok(())
        }
        TimelapseAction::Capture {
            on_layer_cmd,
            out_dir,
            every,
            ext,
            interval,
            timeout,
            wait,
        } => run_timelapse_capture(
            cli,
            on_layer_cmd,
            out_dir,
            *every,
            ext,
            interval.map(Duration::from_secs),
            *timeout,
            *wait,
        ),
        TimelapseAction::Encode {
            input,
            out,
            fps,
            speed,
        } => run_encode(input, out.as_deref(), *fps, *speed),
        TimelapseAction::Park {
            stream_url,
            config,
            out,
            assemble,
            out_fps,
            serve,
            watch_printer,
            width,
            height,
            max_seconds,
        } => run_timelapse_park(ParkArgs {
            stream_url,
            config,
            out,
            assemble: assemble.as_deref(),
            out_fps: *out_fps,
            serve: serve.as_deref(),
            watch_printer: *watch_printer,
            width: *width,
            height: *height,
            max_seconds: *max_seconds,
            cli,
        }),
    }
}

/// Inputs for [`run_timelapse_park`] — bundled to keep the call readable as options grow.
struct ParkArgs<'a> {
    stream_url: &'a str,
    config: &'a std::path::Path,
    out: &'a std::path::Path,
    assemble: Option<&'a std::path::Path>,
    out_fps: u32,
    serve: Option<&'a str>,
    watch_printer: bool,
    width: u32,
    height: u32,
    max_seconds: Option<u64>,
    cli: &'a Cli,
}

/// `bambu timelapse park`: drive the live park miner over a camera's MJPEG stream. No
/// printer/MQTT connection — the park signal comes from the camera, so this just needs
/// the stream URL + a calibrated tuning. Blocks until the stream ends, `--max-seconds`
/// elapses, or the process is interrupted; reports each park to stderr and a final
/// summary (JSON with `--json`).
fn run_timelapse_park(args: ParkArgs) -> Result<(), CliError> {
    let ParkArgs {
        stream_url,
        config,
        out,
        assemble,
        out_fps,
        serve,
        watch_printer,
        width,
        height,
        max_seconds,
        cli,
    } = args;
    // No baked defaults: a missing knob is a hard error, not a silent stale value.
    let raw = std::fs::read_to_string(config).map_err(|e| {
        CliError::new(
            exit::VALIDATION,
            format!("reading tuning config {}: {e}", config.display()),
        )
    })?;
    let tuning: ParkTuning = serde_json::from_str(&raw).map_err(|e| {
        CliError::new(
            exit::VALIDATION,
            format!(
                "invalid tuning config {} (no defaults): {e}",
                config.display()
            ),
        )
    })?;
    std::fs::create_dir_all(out)
        .map_err(|e| CliError::new(exit::GENERAL, format!("creating {}: {e}", out.display())))?;

    let cap = ParkCapture {
        id: "park".to_string(),
        stream_url: stream_url.to_string(),
        tuning,
    };
    // Every stop source — Ctrl-C, --max-seconds, and --serve's print-end — converges on
    // this one flag, which run_park_camera's watchdog turns into an ffmpeg kill + clean
    // unwind (final summary + --assemble).
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        // A second Ctrl-C is left to the OS default (hard kill) in case cleanup hangs.
        let _ =
            ctrlc::set_handler(move || cancel.store(true, std::sync::atomic::Ordering::Relaxed));
    }
    if let Some(secs) = max_seconds {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    if let Some(base) = serve {
        spawn_serve_autostop(base, &cancel)?;
    } else if watch_printer {
        spawn_printer_autostop(cli, &cancel)?;
    }

    eprintln!("watching {stream_url} -> {}", out.display());
    eprintln!(
        "  live preview: open {}/latest_park.jpg in an auto-reloading viewer \
         (e.g. feh --reload 1 {}/latest_park.jpg)",
        out.display(),
        out.display()
    );
    let auto_stop = if serve.is_some() {
        "print end (via serve), "
    } else if watch_printer {
        "print end (via printer), "
    } else {
        ""
    };
    eprintln!(
        "  stops on: {}{}Ctrl-C",
        auto_stop,
        max_seconds.map_or(String::new(), |s| format!("{s}s, ")),
    );

    let mut parks = 0u64;
    let mut on_park = |ev| match ev {
        ParkEvent::Written => {
            eprintln!("park #{parks}");
            parks += 1;
        }
        // A replace refines the last park (stronger frame, same layer) — not a new one.
        ParkEvent::Replaced => {
            eprintln!("park #{} updated (stronger frame)", parks.saturating_sub(1))
        }
        ParkEvent::Dropped => eprintln!("warning: a park frame was dropped (ring JPEG missing)"),
    };
    let stats = run_park_camera(
        &cap,
        out,
        width as usize,
        height as usize,
        &cancel,
        &mut on_park,
    )
    .map_err(|e| CliError::new(exit::GENERAL, e))?;

    if stats.frames == 0 {
        return Err(CliError::new(
            exit::TRANSPORT,
            format!("read 0 frames from {stream_url} — check the URL and that ffmpeg can open it"),
        ));
    }
    eprintln!(
        "done: {} parks ({} frames, {} replaced, {} dropped) -> {}",
        stats.parks,
        stats.frames,
        stats.replaced,
        stats.dropped,
        out.display()
    );

    let assembled = match assemble {
        Some(mp4) if stats.parks > 0 => {
            assemble_park_mp4(out, mp4, out_fps)?;
            eprintln!("assembled {}", mp4.display());
            Some(mp4.to_string_lossy().to_string())
        }
        Some(_) => {
            eprintln!("nothing to assemble (no parks captured)");
            None
        }
        None => None,
    };

    if want_json(cli) {
        print_json(&serde_json::json!({
            "out": out.to_string_lossy(),
            "frames": stats.frames,
            "parks": stats.parks,
            "replaced": stats.replaced,
            "dropped": stats.dropped,
            "assembled": assembled,
        }));
    }
    Ok(())
}

/// Assemble the accumulated `park_%06d.jpg` sequence in `out_dir` into `mp4` at `fps`.
fn assemble_park_mp4(
    out_dir: &std::path::Path,
    mp4: &std::path::Path,
    fps: u32,
) -> Result<(), CliError> {
    // Shared with the serve's download endpoint — one ffmpeg assembly in the library.
    crate::captures::assemble_mp4(out_dir, crate::captures::CaptureKind::Park, mp4, fps).map_err(
        |e| {
            let code = if e.contains("ffmpeg not found") {
                exit::VALIDATION
            } else {
                exit::GENERAL
            };
            CliError::new(code, e)
        },
    )
}

/// Spawn the `--serve` auto-stop poller: read a running serve's `/api/status` on an
/// interval, feed it through the pure print-lifecycle state machine, and flip `cancel`
/// once the print ends (after having been active). No MQTT from here — serve owns the
/// single printer connection — so it never conflicts. Transient poll failures are skipped
/// (the run still stops on Ctrl-C / --max-seconds).
#[cfg(feature = "server")]
fn spawn_serve_autostop(
    base: &str,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), CliError> {
    // Fail fast if serve isn't reachable, rather than silently never auto-stopping.
    fetch_serve_status(base)?;
    let base = base.to_string();
    let cancel = cancel.clone();
    std::thread::spawn(move || {
        let mut activity = PrintActivitySession::new(true);
        while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok(status) = fetch_serve_status(&base)
                && activity.observe(&status) == ActivityAction::Stop
            {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    Ok(())
}

#[cfg(not(feature = "server"))]
fn spawn_serve_autostop(
    _base: &str,
    _cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), CliError> {
    Err(CliError::new(
        exit::VALIDATION,
        "--serve needs the `server` feature (not compiled into this build)",
    ))
}

/// Spawn the `--watch-printer` auto-stop poller: open a DIRECT MQTT connection to the
/// configured printer (profile / BAMBU_* env) and watch its print lifecycle through the
/// pure [`PrintActivitySession`], flipping `cancel` once the print ends. The A1 accepts a
/// second MQTT connection (device-verified), so this runs fine alongside a `bambu serve`.
///
/// Uses [`monitor`](LanMqttClient::monitor) (auto-reconnecting; the timeout is a *stall*
/// window reset on every report) with a periodic pushall, so it watches INDEFINITELY
/// across a long print — or while armed before it starts — and only gives up if the
/// printer is unreachable for the whole stall window. The target is resolved up front
/// (fail-fast on a missing config); a later disappearance is a non-fatal warning, since
/// --max-seconds / Ctrl-C still stop the run.
fn spawn_printer_autostop(
    cli: &Cli,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), CliError> {
    let target = resolve_target(cli)?;
    let cancel = cancel.clone();
    std::thread::spawn(move || {
        use std::sync::atomic::Ordering::Relaxed;
        // Stall window: monitor only returns after no report for this long. The 30s
        // pushall keeps reports flowing (idle or printing), so it watches indefinitely
        // while the printer responds, auto-reconnecting through transient drops.
        let client = LanMqttClient::new(target).with_timeout(Duration::from_secs(120));
        let mut activity = PrintActivitySession::new(true);
        // Retry loop: monitor returns when WE stop it (print end / cancel) or after a
        // sustained outage (a stall returns Ok, a hard error returns Err). If we didn't
        // stop it, auto-stop is momentarily unarmed — say so (never exit silently) and
        // re-enter, so it RESUMES once the printer responds again. --max-seconds / Ctrl-C
        // stay as backstops throughout.
        while !cancel.load(Relaxed) {
            let mut on_update = |state: &ReportState| -> WatchStep {
                if cancel.load(Relaxed) {
                    return WatchStep::Stop; // another stop source fired
                }
                let st = PrinterStatus::from_state(state.get());
                if activity.observe(&st) == ActivityAction::Stop {
                    cancel.store(true, Relaxed);
                    WatchStep::Stop
                } else {
                    WatchStep::Continue
                }
            };
            let result = client.monitor(Some(Duration::from_secs(30)), &mut on_update);
            if cancel.load(Relaxed) {
                break; // we (or another stop source) ended the run
            }
            match result {
                Err(e) if !matches!(e, ClientError::Timeout(_)) => {
                    eprintln!("warning: printer auto-stop watch error: {e}; retrying…")
                }
                _ => eprintln!(
                    "warning: printer unreachable — print-end auto-stop paused, retrying…"
                ),
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    Ok(())
}

/// Default mp4 path for an `encode` input: the input path with a `.mp4` suffix
/// (a `frames/` dir → `frames.mp4`; `plain.mjpeg` → `plain.mp4`).
fn default_mp4_out(input: &std::path::Path) -> std::path::PathBuf {
    input.with_extension("mp4")
}

/// Whether `input` is a `.mjpeg` stream file (vs an image-sequence directory).
fn is_mjpeg(input: &std::path::Path) -> bool {
    input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mjpeg"))
}

/// Build the ffmpeg argument vector to encode `input` → `out`. A directory is an
/// image sequence (`frame_*.jpg`, the smooth/sampled frames); a `.mjpeg` file is a
/// multipart stream (the plain recording). Pure, so the command shape is tested
/// without running ffmpeg.
fn build_ffmpeg_args(
    input: &std::path::Path,
    out: &std::path::Path,
    fps: u32,
    speed: u32,
) -> Result<Vec<String>, CliError> {
    let fps = fps.max(1);
    let speed = speed.max(1);
    let mut args: Vec<String> = vec!["-y".into()];
    if input.is_dir() {
        // Image sequence: the input framerate sets the timelapse speed.
        args.extend(["-framerate".into(), fps.to_string()]);
        args.extend(["-pattern_type".into(), "glob".into()]);
        args.extend(["-i".into(), format!("{}/frame_*.jpg", input.display())]);
        if speed > 1 {
            // framestep drops frames; setpts re-times the survivors to `fps` so it
            // actually plays faster (not the original spacing with gaps).
            args.extend([
                "-vf".into(),
                format!("framestep={speed},setpts=N/{fps}/TB"),
                "-r".into(),
                fps.to_string(),
            ]);
        }
    } else if is_mjpeg(input) {
        // Multipart MJPEG stream: re-time the frames to `fps` (keeping every
        // `speed`-th to fast-forward).
        args.extend(["-f".into(), "mpjpeg".into()]);
        args.extend(["-i".into(), input.display().to_string()]);
        let vf = if speed > 1 {
            format!("framestep={speed},setpts=N/{fps}/TB")
        } else {
            format!("setpts=N/{fps}/TB")
        };
        args.extend(["-vf".into(), vf, "-r".into(), fps.to_string(), "-an".into()]);
    } else {
        return Err(CliError::new(
            exit::VALIDATION,
            format!(
                "{}: encode input must be a directory of frame_*.jpg or a .mjpeg file",
                input.display()
            ),
        ));
    }
    args.extend(
        [
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ]
        .map(String::from),
    );
    args.push(out.display().to_string());
    Ok(args)
}

/// `bambu timelapse encode`: run ffmpeg (if present) to turn a recording into mp4.
fn run_encode(
    input: &std::path::Path,
    out: Option<&std::path::Path>,
    fps: u32,
    speed: u32,
) -> Result<(), CliError> {
    if !input.exists() {
        return Err(CliError::new(
            exit::VALIDATION,
            format!("{}: no such file or directory", input.display()),
        ));
    }
    let out = out
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| default_mp4_out(input));
    let args = build_ffmpeg_args(input, &out, fps, speed)?;

    // ffmpeg is an optional, runtime dependency — fail clearly if it's missing.
    let status = std::process::Command::new("ffmpeg")
        .args(&args)
        .status()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                CliError::new(
                    exit::VALIDATION,
                    "ffmpeg not found on PATH — install ffmpeg to encode mp4",
                )
            } else {
                CliError::new(exit::GENERAL, format!("running ffmpeg: {e}"))
            }
        })?;
    if !status.success() {
        return Err(CliError::new(
            exit::GENERAL,
            format!("ffmpeg exited with {status}"),
        ));
    }
    eprintln!("encoded {}", out.display());
    println!("{}", out.display());
    Ok(())
}

fn timelapse_set(cli: &Cli, control: TimelapseControl, timeout_secs: u64) -> Result<(), CliError> {
    let client = connect_client(cli, timeout_secs)?;
    eprintln!("setting timelapse {} …", control.as_str());
    report_command_outcome(
        cli,
        client.send_and_verify(&ProtoCommand::IpcamTimelapse(control))?,
    )
}

/// Drive an external camera: watch the active print and run a capture command on
/// each new layer. This is the workaround for a missing/broken built-in camera —
/// the printer's own `layer_num` is the trigger; the user supplies any capture
/// tool. Capture runs as argv (no shell) with `{frame}`/`{layer}`/`{outdir}`
/// substituted; a failed grab is logged and skipped so it never aborts the watch.
// A CLI handler fanning out one flag per parameter — grouping them into a struct
// would add indirection without making the call site (a single match arm) clearer.
#[allow(clippy::too_many_arguments)]
fn run_timelapse_capture(
    cli: &Cli,
    on_layer_cmd: &[String],
    out_dir: &std::path::Path,
    every: u64,
    ext: &str,
    interval: Option<Duration>,
    timeout_secs: u64,
    wait: bool,
) -> Result<(), CliError> {
    if every == 0 {
        return Err(CliError::new(exit::VALIDATION, "--every must be >= 1"));
    }
    if ext.is_empty() || ext.len() > 12 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(CliError::new(
            exit::VALIDATION,
            "--ext must be 1-12 alphanumeric characters (e.g. jpg, png)",
        ));
    }
    std::fs::create_dir_all(out_dir)
        .map_err(|e| CliError::new(exit::GENERAL, format!("create {}: {e}", out_dir.display())))?;
    let client = connect_client(cli, timeout_secs)?;

    if wait {
        eprintln!(
            "waiting for a print to start, then capturing every {} layer(s) to {} …",
            every,
            out_dir.display()
        );
    } else {
        eprintln!(
            "watching the active print; capturing every {} layer(s) to {} …",
            every,
            out_dir.display()
        );
    }

    // Run captures on a dedicated worker thread fed by a channel, so a slow
    // capture command never blocks the MQTT event loop (which would miss layer
    // updates and risk tripping the keepalive). The watch callback only enqueues.
    let (tx, rx) = std::sync::mpsc::channel::<(std::path::PathBuf, i64)>();
    let worker = {
        let argv = on_layer_cmd.to_vec();
        let dir = out_dir.to_path_buf();
        std::thread::spawn(move || {
            let (mut captured, mut failures) = (0u64, 0u64);
            for (frame, layer) in rx {
                match run_capture_cmd(&argv, &frame, layer, &dir) {
                    Ok(()) => {
                        captured += 1;
                        eprintln!("captured frame (layer {layer}) -> {}", frame.display());
                    }
                    Err(e) => {
                        failures += 1;
                        eprintln!("capture failed at layer {layer}: {e} (continuing)");
                    }
                }
            }
            (captured, failures)
        })
    };

    // The pure `CaptureSession` (core) decides per status snapshot whether to
    // grab a frame or stop; here we only turn a `Capture` into a queued frame.
    // Scope the callback so its borrow of `tx` ends before we drop `tx` (which
    // signals the worker to finish and lets us join it for the final counts).
    let watch_result = {
        let mut session = CaptureSession::new(every, wait);
        let mut on_update = |state: &ReportState| -> WatchStep {
            let st = PrinterStatus::from_state(state.get());
            match session.observe(&st) {
                CaptureAction::Capture { frame_no, layer } => {
                    let frame = out_dir.join(format!("frame_{frame_no:06}_layer_{layer:05}.{ext}"));
                    // Enqueue; the worker captures. send fails only if the worker
                    // died, which we surface via the join below.
                    let _ = tx.send((frame, layer));
                    WatchStep::Continue
                }
                CaptureAction::Continue => WatchStep::Continue,
                CaptureAction::Stop => WatchStep::Stop,
            }
        };
        client.watch(interval, &mut on_update)
    };
    // Close the channel and drain the worker (runs any queued captures), then
    // read the tallies it accumulated.
    drop(tx);
    let (captured, failures) = worker.join().unwrap_or((0, 0));

    let ended_by = match &watch_result {
        Ok(_) => "terminal",
        Err(ClientError::Timeout(_)) => "timeout",
        Err(_) => "error",
    };
    // A hard transport error (not a stall) is still a failure to report.
    if let Err(e) = watch_result
        && !matches!(e, ClientError::Timeout(_))
    {
        return Err(e.into());
    }

    eprintln!("done: {captured} frame(s) captured, {failures} failure(s) ({ended_by})");
    let suggested = ffmpeg_suggestion(out_dir, ext);
    if want_json(cli) {
        print_json(&serde_json::json!({
            "captured": captured,
            "failures": failures,
            "out_dir": out_dir.to_string_lossy(),
            "ended_by": ended_by,
            "suggested_assemble": (captured > 0).then_some(suggested.clone()),
        }));
    }
    if captured == 0 {
        eprintln!(
            "no frames captured — start this during an active print (the printer \
             must be RUNNING and advancing layers), or pass --wait to launch it \
             first and have it wait for the print to start."
        );
        return Ok(());
    }
    // Frames are written; stitching is left to the user (avoids a second
    // command-with-flags arg, and ffmpeg invocations vary). Print the suggestion.
    if !want_json(cli) {
        println!("to build a video:\n  {suggested}");
    }
    Ok(())
}

/// A suggested `ffmpeg` line to stitch the frames (glob handles the layer suffix
/// in frame names; sequential `frame_NNNNNN` keeps them ordered).
fn ffmpeg_suggestion(out_dir: &std::path::Path, ext: &str) -> String {
    let dir = out_dir.display();
    format!(
        "ffmpeg -framerate 12 -pattern_type glob -i '{dir}/frame_*.{ext}' \
         -c:v libx264 -pix_fmt yuv420p {dir}/timelapse.mp4"
    )
}

/// Substitute the capture-command tokens in one argv element. Pure so the
/// (security-relevant) substitution is unit-testable; values land in distinct
/// argv elements and are never re-parsed by a shell.
fn subst_capture_tokens(s: &str, frame: &str, layer: i64, out_dir: &str) -> String {
    s.replace("{frame}", frame)
        .replace("{layer}", &layer.to_string())
        .replace("{outdir}", out_dir)
}

/// Run one capture command (argv, no shell), substituting frame/layer/outdir.
fn run_capture_cmd(
    argv: &[String],
    frame: &std::path::Path,
    layer: i64,
    out_dir: &std::path::Path,
) -> Result<(), String> {
    let frame = frame.to_string_lossy();
    let dir = out_dir.to_string_lossy();
    let subst = |s: &str| subst_capture_tokens(s, &frame, layer, &dir);
    let prog = subst(&argv[0]);
    let args: Vec<String> = argv[1..].iter().map(|a| subst(a)).collect();
    let status = std::process::Command::new(&prog)
        .args(&args)
        .status()
        .map_err(|e| format!("spawn {prog:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{prog:?} exited with {status}"))
    }
}

/// Resolve a connection target from the selected profile + overrides.
fn resolve_target(cli: &Cli) -> Result<ResolvedTarget, CliError> {
    let cfg = Config::load_or_default(&config_path()?)?;
    let profile = selected_profile_name(cli, &cfg)?.and_then(|n| cfg.profile(&n).cloned());
    let overrides = flag_overrides(cli).over(Overrides::from_env());
    Ok(config::resolve(profile.as_ref(), &overrides)?)
}

/// Resolve the target and build a client with the given timeout (shared setup
/// for control commands).
fn connect_client(cli: &Cli, timeout_secs: u64) -> Result<LanMqttClient, CliError> {
    Ok(LanMqttClient::new(resolve_target(cli)?).with_timeout(Duration::from_secs(timeout_secs)))
}

/// Map a control command's verification outcome to output + an exit code.
///
/// Under `--json` the outcome is emitted to stdout as a stable object for every
/// variant (so an agent gets a machine-readable verdict on writes, not just
/// reads); the exit code is unchanged. Without `--json` the verdict is the exit
/// code plus a human line (stderr).
fn report_command_outcome(cli: &Cli, outcome: CommandOutcome) -> Result<(), CliError> {
    report_command_outcome_as(
        cli,
        outcome,
        "verified: the printer confirmed the command took effect",
        true,
    )
}

/// As [`report_command_outcome`], with the wording used on success.
///
/// Only the human line varies. The JSON stays byte-identical across callers —
/// it is a contract agents parse, and "this line reads wrong for G-code" is no
/// reason to invent a fourth outcome value that no parser knows.
fn report_command_outcome_as(
    cli: &Cli,
    outcome: CommandOutcome,
    success_line: &str,
    effect_observed: bool,
) -> Result<(), CliError> {
    if want_json(cli) {
        let v = match &outcome {
            // `confirms` says what "verified" covered. Without it an agent
            // reading `"outcome": "verified"` for a G-code line concludes the
            // motion happened — the same misreading the human line now guards
            // against, and machines get no parenthetical to save them.
            CommandOutcome::Verified => serde_json::json!({
                "outcome": "verified",
                "confirms": if effect_observed { "effect" } else { "ack" },
            }),
            CommandOutcome::Rejected { reason } => {
                serde_json::json!({ "outcome": "rejected", "reason": reason })
            }
            CommandOutcome::Unverified { stage } => serde_json::json!({
                "outcome": "unverified",
                "stage": match stage {
                    VerifyStage::Ack => "ack",
                    VerifyStage::Effect => "effect",
                },
            }),
        };
        print_json(&v);
    }
    match command_outcome_error(&outcome) {
        None => {
            if !want_json(cli) {
                eprintln!("{success_line}");
            }
            Ok(())
        }
        Some(e) => Err(e),
    }
}

// What the printer actually told us about a raw G-code line, and what it did
// not. Both keep the shared state word (`verified`, the `CommandOutcome`
// variant `--json` reports) and let the parenthetical carry what it means here
// — the bug was the old line ASSERTING the effect happened, not the word. A
// human line naming a different state than the JSON would just be a second
// inconsistency. Kept as constants so the single-line and sequence paths
// cannot drift apart.
const GCODE_MOTION_NOTE: &str =
    "the printer does not report when the motion finishes, so it may still be running";
/// The `--wait` counterpart: the one case where the motion *is* known to be over.
const GCODE_SETTLED_NOTE: &str =
    "the printer's G-code queue then drained, so the motion has finished";
const GCODE_ACCEPTED_NOTE: &str = "verified: the printer acknowledged the command \
    (a G-code line has no confirmable effect, so the motion may still be running)";

/// The error a *not-confirmed* outcome means — exit code and message; `None`
/// when the printer confirmed the command.
///
/// Split out of [`report_command_outcome`] because a rejection and a verify
/// timeout are the common way a sequence fails half-way, and the caller has to
/// be able to wrap that message with the step that stopped it. Folding them
/// into the reporting step would have hidden them behind a bare "the printer
/// rejected…" with no line number.
fn command_outcome_error(outcome: &CommandOutcome) -> Option<CliError> {
    match outcome {
        CommandOutcome::Verified => None,
        CommandOutcome::Rejected { reason } => Some(CliError::new(
            exit::DEVICE_REJECTED,
            format!("the printer rejected the command: {reason}"),
        )),
        CommandOutcome::Unverified {
            stage: VerifyStage::Ack,
        } => Some(CliError::new(
            exit::VERIFY_TIMEOUT,
            "command published but not acknowledged within the timeout (unverified)",
        )),
        CommandOutcome::Unverified {
            stage: VerifyStage::Effect,
        } => Some(CliError::new(
            exit::VERIFY_TIMEOUT,
            "command was acknowledged but its effect never showed in the report \
             (the printer's state didn't change — e.g. a print that won't start \
             or a light that won't switch); unverified — check `bambu status`",
        )),
    }
}

/// A print is "done" for watching once it finishes, fails, or returns to idle.
fn is_watch_terminal(state: GcodeState) -> bool {
    matches!(
        state,
        GcodeState::Finish | GcodeState::Failed | GcodeState::Idle
    )
}

/// Resolve which profile to use: explicit `--printer`, else the configured
/// default. Returns `None` when neither is set (the caller then relies on
/// flag/env overrides). A name that IS set but is not in the config is an error
/// — we never silently fall back to a different target (e.g. on a `--printer`
/// typo with `BAMBU_*` in the environment).
fn selected_profile_name(cli: &Cli, cfg: &Config) -> Result<Option<String>, CliError> {
    let name = match cli.printer.clone().or_else(|| cfg.default_printer.clone()) {
        Some(n) => n,
        None => return Ok(None),
    };
    if cfg.printers.contains_key(&name) {
        Ok(Some(name))
    } else {
        Err(CliError::from(ConfigError::UnknownProfile(name)))
    }
}

/// JSON output is the default when stdout is not a TTY, or when `--json` is set.
fn want_json(cli: &Cli) -> bool {
    // Output is human-readable by default and JSON only with an explicit
    // `--json` — no TTY auto-detection (that magic surprised users piping into
    // e.g. `watch`). Agents/scripts pass `--json`; matches `gh`'s convention.
    cli.json
}

fn flag_overrides(cli: &Cli) -> Overrides {
    Overrides {
        ip: cli.ip.clone(),
        serial: cli.serial.clone(),
        access_code: cli.access_code.clone(),
        model: cli.model.clone(),
        mqtt_port: cli.mqtt_port,
        ftps_port: cli.ftps_port,
        detect_port: cli.detect_port,
        camera_port: cli.camera_port,
    }
}

fn print_json<T: Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("error: failed to serialize output: {e}"),
    }
}

fn print_status_human(o: &StatusOutput) {
    let s = &o.status;
    println!(
        "printer: {} ({})",
        o.printer.as_deref().unwrap_or("-"),
        o.model
    );
    println!("state:   {}", s.gcode_state.as_deref().unwrap_or("?"));
    // A device-level fault (print_error) is the most important thing to see.
    if let Some(err) = &s.error {
        println!("error:   ⚠ {} (print_error {})", err.hex, err.code);
        for d in &err.descriptions {
            println!("         {d}");
        }
        println!("         {}", err.lookup_url);
    }
    for a in &s.hms {
        println!("hms:     ⚠ {} (severity {})", a.code_hyphen, a.severity);
        for d in &a.descriptions {
            println!("         {d}");
        }
        println!("         {}", a.wiki);
    }
    // Show the current activity only when it's a real special stage; the
    // no-stage markers (0 / 255) just echo idle-or-printing.
    if let (Some(stage), Some(id)) = (s.stage.as_deref(), s.stg_cur)
        && !Stage(id).is_no_stage()
    {
        println!("stage:   {stage} ({id})");
    }
    if let Some(f) = &s.filament {
        let name = f.name.as_deref().or(f.material.as_deref()).unwrap_or("?");
        let color = f
            .color
            .as_deref()
            .map(|c| format!(" #{c}"))
            .unwrap_or_default();
        println!("filament: {name} @ {}{color}", f.location);
    }
    if let (Some(n), Some(b)) = (s.nozzle_temper, s.bed_temper) {
        println!("temps:   nozzle {n:.1}°C / bed {b:.1}°C");
    }
    if let Some(tl) = s.timelapse_mode() {
        println!("timelapse: {tl}");
    }
    if let Some(lvl) = s.spd_lvl {
        let name = SpeedLevel::from_level(lvl)
            .map(|l| l.as_str())
            .unwrap_or("?");
        println!("speed:   {name} ({lvl})");
    }
    if let Some(p) = s.mc_percent {
        let layer = s.layer_num.unwrap_or(0);
        let total = s.total_layer_num.unwrap_or(0);
        let eta = match s.remaining_time_min.filter(|m| *m > 0) {
            Some(m) => format!(", ETA {}", fmt_eta(m)),
            None => String::new(),
        };
        println!("progress: {p}% (layer {layer}/{total}{eta})");
    }
}

/// Format a remaining-time estimate in minutes as `15m` or `1h35m`.
fn fmt_eta(min: i64) -> String {
    if min >= 60 {
        format!("{}h{:02}m", min / 60, min % 60)
    } else {
        format!("{min}m")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InspectedFrom, ams_mapping_preview, fmt_eta, spec_caveat, subst_capture_tokens,
        validate_ams_map,
    };

    #[test]
    fn a_macro_is_refused_when_the_connection_points_at_another_machine() {
        // A hook's (and a sequence's) coordinates describe what is bolted to ONE
        // printer. The connection resolves separately, with flags and BAMBU_*
        // winning, so profile A plus a BAMBU_IP for B would fire A's
        // plate-changer motion at B — which has no changer.
        use super::target_mismatch;
        use crate::config::{Overrides, Profile};
        let profile = Profile {
            ip: "192.0.2.1".into(),
            serial: "S1".into(),
            model: "a1mini".into(),
            mode: "lan".into(),
            access_code: "0".into(),
            sequences: Default::default(),
            hooks: Default::default(),
        };
        assert!(target_mismatch(&Overrides::default(), &profile).is_none());
        // The same machine spelled the same way is not a mismatch.
        assert!(
            target_mismatch(
                &Overrides {
                    ip: Some("192.0.2.1".into()),
                    ..Default::default()
                },
                &profile
            )
            .is_none()
        );
        for (what, ov) in [
            (
                "ip",
                Overrides {
                    ip: Some("192.0.2.9".into()),
                    ..Default::default()
                },
            ),
            (
                "serial",
                Overrides {
                    serial: Some("S9".into()),
                    ..Default::default()
                },
            ),
        ] {
            let m = target_mismatch(&ov, &profile).unwrap_or_default();
            assert!(m.contains(what), "{what}: {m}");
        }
    }

    // ── which printers `serve --all-printers` stands up ──
    #[cfg(feature = "server")]
    mod serve_targets {
        use super::super::all_serve_targets;
        use crate::config::{Config, Overrides, Profile};

        fn cfg(names: &[&str], default: Option<&str>) -> Config {
            let mut cfg = Config {
                default_printer: default.map(str::to_string),
                ..Default::default()
            };
            for (i, n) in names.iter().enumerate() {
                cfg.printers.insert(
                    n.to_string(),
                    Profile {
                        ip: format!("192.0.2.{}", i + 1),
                        serial: format!("S{i}"),
                        model: "a1mini".to_string(),
                        mode: "lan".to_string(),
                        access_code: "00000000".to_string(),
                        sequences: Default::default(),
                        hooks: Default::default(),
                    },
                );
            }
            cfg
        }

        fn names(cfg: &Config, selected: Option<&str>) -> Vec<String> {
            all_serve_targets(
                cfg,
                selected.map(str::to_string),
                &Overrides::default(),
                std::path::Path::new("/nonexistent"),
            )
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect()
        }

        #[test]
        fn the_selected_printer_leads_so_the_unprefixed_paths_keep_their_machine() {
            // Order is the whole back-compat guarantee: the first entry is what
            // `/api/status` reaches, so putting anything else there would move
            // every already-written script to a different printer.
            let cfg = cfg(&["x1c", "a1mini", "p1s"], Some("a1mini"));
            assert_eq!(names(&cfg, Some("a1mini")), ["a1mini", "p1s", "x1c"]);
            assert_eq!(names(&cfg, Some("p1s")), ["p1s", "a1mini", "x1c"]);
        }

        #[test]
        fn with_nothing_selected_the_configured_order_stands() {
            let cfg = cfg(&["x1c", "a1mini"], None);
            assert_eq!(names(&cfg, None), ["a1mini", "x1c"]);
        }

        #[test]
        fn every_profile_is_resolved_from_its_own_config_not_the_selected_ones() {
            let cfg = cfg(&["a1mini", "x1c"], Some("a1mini"));
            let ips: Vec<String> = all_serve_targets(
                &cfg,
                Some("a1mini".to_string()),
                &Overrides::default(),
                std::path::Path::new("/nonexistent"),
            )
            .unwrap()
            .into_iter()
            .map(|t| t.target.ip)
            .collect();
            assert_eq!(ips.len(), 2);
            assert_ne!(ips[0], ips[1], "each printer keeps its own address");
        }

        #[test]
        fn a_connection_override_is_refused_because_it_names_one_machine() {
            // Applying `--ip` to every profile would point them all at one
            // address; ignoring it silently would be worse.
            let cfg = cfg(&["a1mini", "x1c"], Some("a1mini"));
            for ov in [
                Overrides {
                    ip: Some("192.0.2.9".into()),
                    ..Default::default()
                },
                Overrides {
                    serial: Some("S9".into()),
                    ..Default::default()
                },
                Overrides {
                    access_code: Some("1".into()),
                    ..Default::default()
                },
                Overrides {
                    model: Some("a1".into()),
                    ..Default::default()
                },
            ] {
                let err = all_serve_targets(&cfg, None, &ov, std::path::Path::new("/nonexistent"))
                    .unwrap_err();
                assert_eq!(err.code, crate::cli::exit::VALIDATION);
                assert!(err.message.contains("--all-printers"), "{}", err.message);
            }
        }

        #[test]
        fn an_empty_config_says_so_rather_than_serving_nothing() {
            let err = all_serve_targets(
                &cfg(&[], None),
                None,
                &Overrides::default(),
                std::path::Path::new("/nonexistent"),
            )
            .unwrap_err();
            assert_eq!(err.code, crate::cli::exit::VALIDATION);
            assert!(err.message.contains("config add"), "{}", err.message);
        }
    }

    #[test]
    fn the_plan_reports_the_source_it_was_given() {
        // Asserted on the PLAN, not on `label()`: the bug was the formatter
        // hardcoding "on-printer file" while the upload path inspected local
        // bytes, and a label-only test passes with that bug still in place.
        use crate::core::command::Command;
        use crate::core::project::PlateInspection;
        let insp = PlateInspection {
            plate: 1,
            gcode_md5: "abc".into(),
            sidecar_md5: None,
            sidecar_matches: true,
            bed_type: None,
            filament_colors: vec![],
            filament_ids: vec![],
            has_timelapse_blocks: false,
        };
        let source_for = |from| {
            super::start_plan_json(
                &Command::GcodeFile("/x.gcode".into()),
                "/x.gcode",
                Some(&insp),
                None,
                None,
                false,
                from,
            )["inspection"]["source"]
                .as_str()
                .expect("the plan must always say which copy it inspected")
                .to_string()
        };
        let (local, remote) = (
            source_for(InspectedFrom::LocalUpload),
            source_for(InspectedFrom::OnPrinter),
        );
        assert_ne!(local, remote);
        assert!(local.contains("local") && !local.contains("download"));
        assert!(remote.contains("on-printer"));
    }

    #[test]
    fn only_the_device_verified_ams_command_drops_the_spec_caveat() {
        use crate::core::command::{AmsControl, AmsFilamentSetting, Command};
        assert_eq!(
            spec_caveat(&Command::AmsFilamentSetting(Box::new(AmsFilamentSetting {
                ams_id: 0,
                tray_id: 0,
                tray_color: "000000FF".into(),
                tray_type: "PLA".into(),
                tray_info_idx: String::new(),
                nozzle_temp_min: 190,
                nozzle_temp_max: 230,
            }))),
            "",
            "set-filament is device-verified — claiming otherwise makes callers \
             distrust the one AMS command that identifies third-party filament"
        );
        for still_spec in [
            Command::AmsControl(AmsControl::Resume),
            Command::AmsControl(AmsControl::Reset),
            Command::AmsControl(AmsControl::Pause),
        ] {
            assert!(
                spec_caveat(&still_spec).contains("[spec]"),
                "{still_spec:?} is not verified here and must keep saying so"
            );
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn serve_status_url_joins_and_trims_trailing_slash() {
        use super::serve_status_url;
        assert_eq!(
            serve_status_url("http://127.0.0.1:8088"),
            "http://127.0.0.1:8088/api/status"
        );
        // a trailing slash on the base must not double up
        assert_eq!(
            serve_status_url("http://h:8088/"),
            "http://h:8088/api/status"
        );
    }

    #[test]
    fn encode_args_for_an_mjpeg_stream() {
        use super::build_ffmpeg_args;
        use std::path::Path;
        let args = build_ffmpeg_args(
            Path::new("/r/plain.mjpeg"),
            Path::new("/r/plain.mp4"),
            30,
            8,
        )
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-f mpjpeg"), "{joined}");
        assert!(joined.contains("-i /r/plain.mjpeg"));
        assert!(joined.contains("framestep=8"), "speed>1 ⇒ framestep");
        assert!(joined.contains("setpts=N/30/TB"));
        assert!(joined.trim_end().ends_with("/r/plain.mp4"));
    }

    #[test]
    fn encode_args_for_an_image_sequence_dir() {
        use super::build_ffmpeg_args;
        let dir = std::env::temp_dir().join(format!("bambu-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("x.mp4");
        let args = build_ffmpeg_args(&dir, &out, 20, 1).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-framerate 20"), "{joined}");
        assert!(joined.contains("-pattern_type glob"));
        assert!(joined.contains("frame_*.jpg"));
        assert!(!joined.contains("framestep"), "speed=1 ⇒ no framestep");

        // speed>1 must actually speed up: framestep AND a PTS reset (not just drop
        // frames at the original spacing).
        let fast = build_ffmpeg_args(&dir, &out, 20, 4).unwrap().join(" ");
        assert!(fast.contains("framestep=4"), "{fast}");
        assert!(
            fast.contains("setpts=N/20/TB"),
            "stepped frames must be re-timed: {fast}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_rejects_a_non_dir_non_mjpeg_input() {
        use super::build_ffmpeg_args;
        use std::path::Path;
        let e = build_ffmpeg_args(Path::new("/no/such/file.txt"), Path::new("/o.mp4"), 30, 1)
            .unwrap_err();
        assert_eq!(e.code, super::exit::VALIDATION);
    }

    #[test]
    fn default_mp4_out_swaps_the_suffix() {
        use super::default_mp4_out;
        use std::path::Path;
        assert_eq!(
            default_mp4_out(Path::new("/r/plain.mjpeg")),
            Path::new("/r/plain.mp4")
        );
        assert_eq!(
            default_mp4_out(Path::new("/r/ext-1")),
            Path::new("/r/ext-1.mp4")
        );
    }

    #[test]
    fn watch_line_formats_state_progress_and_temps() {
        use super::format_watch_line;
        use crate::core::status::PrinterStatus;
        let st = PrinterStatus::from_state(&serde_json::json!({ "print": {
            "gcode_state": "RUNNING", "mc_percent": 42, "layer_num": 10, "total_layer_num": 240,
            "nozzle_temper": 215.0, "nozzle_target_temper": 245.0,
            "bed_temper": 60.0, "bed_target_temper": 60.0,
        }}));
        let line = format_watch_line(&st);
        for needle in ["RUNNING", "42%", "layer 10/240", "N215/245", "B60/60"] {
            assert!(line.contains(needle), "{needle:?} missing from {line:?}");
        }
    }

    #[test]
    fn watch_key_rounds_temps_so_subdegree_jitter_is_one_line() {
        use super::watch_key;
        use crate::core::status::PrinterStatus;
        let noz = |n: f64| {
            PrinterStatus::from_state(&serde_json::json!({ "print": { "nozzle_temper": n } }))
        };
        // sub-degree jitter folds to the same key (no redundant line)
        assert!(watch_key(&noz(215.1)) == watch_key(&noz(215.4)));
        // a full-degree step is a new key (prints, so heating stays visible)
        assert!(watch_key(&noz(215.0)) != watch_key(&noz(216.0)));
    }

    #[test]
    fn an_hms_only_alert_shows_in_the_watch_line_and_changes_the_key() {
        use super::{format_watch_line, watch_key};
        use crate::core::status::PrinterStatus;
        let quiet = PrinterStatus::from_state(&serde_json::json!({ "print": {
            "gcode_state": "RUNNING", "print_error": 0, "hms": []
        }}));
        let mut alerting = PrinterStatus::from_state(&serde_json::json!({ "print": {
            "gcode_state": "RUNNING", "print_error": 0,
            "hms": [ { "attr": 0x1200_2000u32, "code": 0x0002_0006u32 } ]
        }}));
        alerting.hms[0].descriptions = vec!["slot one could not feed".into()];
        assert!(watch_key(&quiet) != watch_key(&alerting));
        let line = format_watch_line(&alerting);
        assert!(line.contains("HMS 1200-2000-0002-0006"), "{line}");
        assert!(line.contains("slot one could not feed"), "{line}");
    }

    #[test]
    fn eta_formats_minutes_and_hours() {
        assert_eq!(fmt_eta(15), "15m");
        assert_eq!(fmt_eta(59), "59m");
        assert_eq!(fmt_eta(60), "1h00m");
        assert_eq!(fmt_eta(95), "1h35m");
    }

    #[test]
    fn ams_map_range_is_always_checked() {
        // -1..=3 are fine (count unknown).
        assert!(validate_ams_map(&[0, 3, -1], None).is_ok());
        // Out of range -> error even without a filament count.
        assert!(validate_ams_map(&[0, 4], None).is_err());
        assert!(validate_ams_map(&[-2], None).is_err());
    }

    #[test]
    fn ams_map_length_is_judged_against_the_plates_filament_ids() {
        // Against `filament_ids` — what the map is expanded onto — and not
        // `filament_colors`. A plate with a malformed `filament_ids` keeps its
        // colours and loses its ids, so the old check passed a two-entry map
        // and the printer then got it unexpanded, choosing the wrong material.
        assert!(validate_ams_map(&[0, 1], Some(&[0, 1][..])).is_ok());
        assert!(validate_ams_map(&[0, 1], Some(&[0, 1, 2][..])).is_err());
        // 1 entry, 2 filaments -> error (the classic footgun).
        assert!(validate_ams_map(&[0], Some(&[0, 1][..])).is_err());
        // Ids the plate does not declare: one tray is still unambiguous (a
        // single filament is index 0), several are a guess about ordering.
        assert!(validate_ams_map(&[2], Some(&[][..])).is_ok());
        let err = validate_ams_map(&[2, 3], Some(&[][..])).unwrap_err();
        assert!(
            err.message.contains("does not say which filaments"),
            "{}",
            err.message
        );
    }

    #[test]
    fn ams_map_warns_on_multiple_external_spools() {
        let warns = validate_ams_map(&[-1, -1], Some(&[0, 1][..])).unwrap();
        assert!(warns.iter().any(|w| w.contains("external spool")));
        // A single -1 is fine, no warning.
        assert!(
            validate_ams_map(&[0, -1], Some(&[0, 1][..]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ams_preview_pairs_filaments_with_trays() {
        let colors = vec!["#F2754E".to_string(), "#0000FF".to_string()];
        let v = ams_mapping_preview(&colors, &[2, -1]);
        let arr = v.as_array().unwrap();
        assert_eq!(arr[0]["color"], "#F2754E");
        assert_eq!(arr[0]["tray"], 2);
        assert_eq!(arr[0]["source"], "AMS tray 2");
        assert_eq!(arr[1]["tray"], -1);
        assert_eq!(arr[1]["source"], "external spool");
    }

    #[test]
    fn capture_tokens_substitute_per_argv_element() {
        assert_eq!(
            subst_capture_tokens("{outdir}/f_{layer}.jpg", "/t/frame.jpg", 42, "/t"),
            "/t/f_42.jpg"
        );
        assert_eq!(
            subst_capture_tokens("{frame}", "/t/frame.jpg", 7, "/t"),
            "/t/frame.jpg"
        );
        // No tokens -> unchanged.
        assert_eq!(subst_capture_tokens("-r", "/f.jpg", 1, "/t"), "-r");
    }

    #[test]
    fn capture_tokens_do_not_interpret_shell_metacharacters() {
        // The substituted value lands verbatim in a single argv element (no
        // shell parses it), so metacharacters are inert — documents that
        // `bambu timelapse capture` runs argv directly, not via a shell.
        let layer_with_meta = subst_capture_tokens("{frame}", "/t/a b;rm -rf $HOME.jpg", 1, "/t");
        assert_eq!(layer_with_meta, "/t/a b;rm -rf $HOME.jpg");
    }
}

#[derive(Serialize)]
struct StatusOutput {
    printer: Option<String>,
    model: String,
    #[serde(flatten)]
    status: PrinterStatus,
}

/// A profile view with the access code redacted, for `config show`.
#[derive(Serialize)]
struct RedactedProfile<'a> {
    name: &'a str,
    ip: &'a str,
    serial: &'a str,
    model: &'a str,
    mode: &'a str,
    access_code: &'static str,
    /// Names and paths of this printer's sequences. Nothing secret, and it is
    /// the only way to discover what `--sequence` accepts without guessing.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    sequences: &'a std::collections::BTreeMap<String, String>,
    /// Sequences that fire on their own around a print. Something that moves
    /// hardware without being asked belongs in the profile's summary.
    #[serde(skip_serializing_if = "config::Hooks::is_empty")]
    hooks: &'a config::Hooks,
}

impl<'a> RedactedProfile<'a> {
    fn from(name: &'a str, p: &'a Profile) -> Self {
        Self {
            name,
            ip: &p.ip,
            serial: &p.serial,
            model: &p.model,
            mode: &p.mode,
            sequences: &p.sequences,
            hooks: &p.hooks,
            access_code: "<redacted>",
        }
    }
}

impl std::fmt::Display for RedactedProfile<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: ip={} serial={} model={} mode={} access_code={}",
            self.name, self.ip, self.serial, self.model, self.mode, self.access_code
        )?;
        // Listed here too, not just under --json: this is the only way to learn
        // what `--sequence` accepts without guessing a name and reading the
        // error, and most callers never pass --json.
        for (name, path) in self.sequences {
            write!(f, "\n  sequence {name} = {path}")?;
        }
        if let Some(h) = &self.hooks.pre_print {
            write!(f, "\n  hook pre_print = {h}")?;
        }
        Ok(())
    }
}
