# Bambu Lab LAN protocol — observations

Clean-room notes for `bambu-rs`. Everything here is from **the protocol
documentation** ([OpenBambuAPI](https://github.com/Doridian/OpenBambuAPI)) plus
**direct observation of a real printer**; nothing is copied from another
implementation. Where the device and the docs disagree, the device wins.

Each fact is tagged:

- **[observed]** — confirmed on the hardware we have (an **A1 mini**, model code
  `N1`, firmware `01.07.02.00`, `hw_ver AP05`, an AMS-Lite-class unit attached),
  on 2026-06-13.
- **[spec]** — from OpenBambuAPI / Bambu's vendor data; not (yet) device-verified.

Reproduce captures with `tools/capture_pushall.py` / `tools/capture_get_version.py`
/ `tools/capture_report_delta.py` (records the pushall + every subsequent delta
over a window — run it, then trigger a change to observe its wire format). All
stdlib only, read-only. Scrubbed fixtures live in `tests/fixtures/`.

## Transport

- **MQTT over TLS, port 8883.** Username `bblp`, password = the 8-digit LAN
  access code (also the FTPS and camera password). **[observed]**
- The printer's TLS cert is **self-signed X.509 *version 1*** (CN = serial,
  issuer `BBL CA`, RSA-2048/SHA-256). rustls/webpki reject v1 certs
  (`UnsupportedCertVersion`), so the client accepts any cert and skips handshake
  signature validation (OpenSSL `CERT_NONE` equivalent) — acceptable only for
  this LAN-direct, self-signed case. **[observed]**
- Topics: `device/{serial}/report` (printer → client) and
  `device/{serial}/request` (client → printer). **[observed]**
- **FTPS:** implicit TLS, port 990, same `bblp` + access code. **[spec]**
- **Camera:** A1/P1 use a proprietary JPEG stream on TCP 6000; X1/X1E/H2D use
  RTSP over TLS on 322. **[spec]**

### Concurrent MQTT connections — the "1-connection limit" did NOT reproduce

The A1/P1 are widely said to allow only **one** LAN MQTT client (a 2nd connection
kicks the 1st — the HA-vs-Studio churn). On **this A1 mini (fw 01.07.02.00) it did
not reproduce**: two simultaneous TLS-MQTT connections both stayed up and both
received the `pushall` + deltas for the test window (~17 s), with **distinct and
even identical** `client_id`s — so this broker enforces neither a 1-connection
limit nor client-id uniqueness. Two concurrent `bambu status` also both succeed.
**[observed]**

Caveat (scope of the test): 2 connections, read-only (subscribe + pushall),
~17 s — untested at 3+ connections, past the 60 s keep-alive, or under control
load. We still **connect-per-op** (a short connection per command — simple and
safe regardless) but use a **unique `client_id` per connection**
(`bambu-rs-<pid>-<n>`) so concurrent ops (e.g. `job start --watch` +
`timelapse capture`) never collide. So timelapse capture works **either**
sequentially (start the print, then capture) **or** concurrently with a watch.

## Access modes (decides what works)

| Printer setting | LAN MQTT :8883 | reads | control (writes) |
| --- | --- | --- | --- |
| LAN/Local Mode **OFF** | **connection refused** | ✗ | ✗ |
| LAN Mode ON, Developer Mode **OFF** | connects | ✓ | **silently dropped** (ACS) |
| LAN Mode ON **+ Developer Mode ON** | connects | ✓ | ✓ |

All three rows are **[observed]**. Note `pushing.pushall` is a *read* and works
whenever connected, so a working pushall does **not** prove control works.
Control requires **both** LAN Mode and Developer Mode.

## Discovery (SSDP)

The printer answers/announces over SSDP (multicast `239.255.255.250`, UDP ports
1990/2021). The `DevModel.bambu.com` header carries the model code; `USN`
carries the serial. **[observed]**

## Model codes

Vendor-canonical `model_id` (from `BambuStudio/resources/printers/<code>.json`),
which for the A1 family also matches the SSDP `DevModel`:

| Model | code |
| --- | --- |
| A1 mini | `N1` **[observed]** |
| A1 | `N2S` |
| P1P / P1S | `C11` / `C12` |
| X1 Carbon / X1 | `BL-P001` / `BL-P002` |
| X1E | `C13` |
| H2D | `O1D` |

`N1 = A1 mini` and `N2S = A1` — the once-"common" inverse is wrong. The legacy
SSDP strings `3DPrinter-X1-Carbon` / `3DPrinter-X1` normalise to `BL-P001` /
`BL-P002`. `BL-A001` is the **AMS** firmware code, *not* the A1 printer. **[spec]**
`hw_ver AP05` is shared across the A1 family (incl. the A1 mini), so it does not
distinguish A1 from A1 mini. **[observed]**

## Report (`push_status`)

A `pushall` request (`{"pushing":{"sequence_id":"0","command":"pushall"}}`) is
answered by a message whose `print.command == "push_status"` with ~64 fields.
The A1/P1 class then pushes **deltas** (only the changed fields); the client must
cache and merge. **[observed]**

**`print.msg` is the full-vs-delta flag, not `command`.** The full snapshot has
`msg == 0` (~64 fields); the periodic deltas have `msg == 1` (a handful of
changed fields) — **but both carry `command == "push_status"`**. So "is this the
full snapshot?" must check `msg == 0`, not the command (a delta would otherwise
look full). Captured with `tools/capture_report_delta.py` (4 idle deltas were all
`msg == 1`, so `msg` is a type flag, not an incrementing sequence). **[observed]**

Field notes **[observed]**:

- Fan speeds are **strings** (`cooling_fan_speed: "0"`); temperatures are floats.
- `hms` is an array of `{attr, code}` (empty = no active alerts).
- `lights_report` is an array (e.g. `[{node:"chamber_light", mode:"off"}]`),
  keyed by `node`. This A1 mini reports **only** `chamber_light` — no
  `work_light` — so `system.ledctrl` with `led_node:"work_light"` ACKs but never
  shows up in `lights_report` (→ verified as *unverified*). work_light is
  **[spec]**, present on other models. **[observed]**
- `spd_lvl` is the active print-speed level: 1 silent, 2 standard, 3 sport,
  4 ludicrous. `print.print_speed` (param = the level) sets it; the change is
  reflected in `spd_lvl` even while idle (verified: standard↔sport). **[observed]**
- `chamber_temper` is reported (`5`) on the A1 but is **not a real sensor** —
  only X1/X1E/H2D have one. Surface it only for those models.
- `home_flag` is a bitfield of per-axis homed state; it changes during a home,
  so it (and `mc_print_sub_stage`) reflect ad-hoc motion that `gcode_state`
  doesn't.
- `gcode_state` tokens: `IDLE`, `PREPARE`, `RUNNING`, `PAUSE`, `FINISH`,
  `FAILED`, `SLICING`, `INIT`, `OFFLINE`.

### Print stages (`stg_cur`)

`stg_cur` is a small integer naming the printer's **current activity** — the one
report field that tracks ad-hoc motion (homing, bed leveling, calibration
sweeps, filament changes) independently of `gcode_state`. The id→name table is
spec-derived (OpenBambuAPI); names map to `src/core/stage.rs`.

**Two values mean "no special activity": `0` and `255` (`0xFF`).** A real A1
mini reports `stg_cur=0` both while laying down filament *and while idle* (the
idle `pushall` fixture has `gcode_state=IDLE`, `stg_cur=0`), and reports
`stg_cur=255` after a job ends (`gcode_state=FINISH`, `stg_cur=255` — the
calibration above finished at exactly this). So read `stg_cur` **together with
`gcode_state`**: neither sentinel tells you whether the printer is busy;
`gcode_state` does. **[observed]**

Stages confirmed on the A1 mini during a `bed_level + vibration` calibration
(`bambu calibrate auto --confirm`), in order: **[observed]**

| `stg_cur` | name | seen during |
|---|---|---|
| 14 | `cleaning_nozzle_tip` | nozzle heated to ~168°C, then cooled |
| 3  | `sweeping_xy_mech_mode` | vibration-compensation XY sweep |
| 1  | `auto_bed_leveling` | bed-level probing (~minutes), nozzle held ~140°C |

This is concrete evidence that **motion/activity *is* observable** in the LAN
report: `stg_cur` transitions through these stages while `gcode_state` stays
`RUNNING` and `mc_percent` advances. The remaining names in the table are the
spec's claim, not yet device-verified.

### Two kinds of `sequence_id`

- The periodic `push_status` report carries the **printer's own** counter (not
  an echo of our request). **[observed]**
- A **command ACK** echoes the request's `sequence_id` and adds
  `result`/`reason`. **[observed]**

## Commands and verification

Request payloads are a single-key envelope keyed by **category**:

```json
{ "print": { "sequence_id": "1", "command": "gcode_line", "param": "G28" } }
```

Categories: `pushing` (pushall), `info` (get_version), `print` (pause/resume/
stop/gcode_line/project_file/…), `system` (ledctrl/reboot/…), `camera`
(ipcam_timelapse/…). `sequence_id` is a stringified counter.

**Verify-by-reread via the ACK** (the primary verify signal): after sending a
command with `sequence_id = N`, watch for a report under the **same category**
where `sequence_id == N`, then read `result`:

```
sent : { "print":  { "sequence_id":"1", "command":"gcode_line", "param":"G28" } }
ack  : { "print":  { "sequence_id":"1", "param":"G28", "result":"success", "reason":"success" } }
```

`system.ledctrl` is ACKed under `/system/...`, not `/print/...`. **[observed]**

A raw `gcode_line` (e.g. `G28`) executes but does **not** change
`gcode_state`/`stg_cur` — those track print *jobs*. Verify it via the ACK
(and, for a home, `home_flag`); raw coordinates are not in the report. **[observed]**

**The ACK is necessary but not sufficient.** `result == "success"` only means the
command was *accepted*. A real fault can still follow: observed on the A1 mini, a
`project_file` ACKed `success` yet the print never started — `gcode_state` stayed
`IDLE` and `print_error` became `0x0500C010` (a failing SD card). So for commands
with an observable effect, also confirm the effect in the report and watch for a
**new** `print_error` (capture the baseline before sending). `subtask_name` is
**not** a reliable "started" signal — it updated to the new job even though the
print never began. **[observed]** (see `src/core/verify.rs`)

### Machine control via `gcode_line` (dashboard `/api/*`) **[observed]**

Confirmed on the A1 mini through the machine-control endpoints (idle printer):

- **Home** `G28` (and `G28 X`/`Y`/`Z`) — ACKs `success`.
- **Multi-line `gcode_line` works**: a single `gcode_line` whose `param` contains
  `\n`-separated statements is **accepted and ACKed** — e.g. jog sends one command
  `"G91\nG1 Z5 F600\nG90"` (relative move, then restore absolute). So jog/extrude
  ship as one command, not three. (Even if a future firmware only ran the first
  line, every sliced job's preamble re-asserts `G90`, so a leaked relative mode
  isn't a print hazard — but the A1 runs the whole payload.)
- **Set temperature**: `M104 S{c}` / `M140 S{c}` (no-wait forms) move
  `nozzle_target` / `bed_target` in the report (readback confirmed: `M104 S50` →
  `nozzle_target=50`, `S0` → `0`). Never use the `M109`/`M190` wait-forms from a
  control surface — they stall the queue.
- **Cold-extrude guard** is enforced client-side against the live `nozzle_temper`
  (refused below 170 °C), distinct from the unconditional `M302` block.
- Extrude `M83\nG1 E{d} F{f}\nM82`, disable steppers `M84` — same ACK semantics.

## Printing a job: on-printer file layout + `project_file`

The printer's FTP root has, among others, two dirs that matter for printing
**[observed]**:

- `/cache` — Bambu Studio's upload area. Holds project `.3mf` *and* extracted
  per-plate `*_plate_1.gcode` files.
- `/model` — the user-visible model library: proper sliced `*.gcode.3mf`.

A sliced `.gcode.3mf` is a zip containing `Metadata/plate_N.gcode`,
`Metadata/plate_N.gcode.md5`, `Metadata/plate_N.json`, `3D/3dmodel.model`, plate
PNGs, `project_settings.config`, etc. **[observed]** `plate_N.gcode.md5` holds the
md5 of `plate_N.gcode` as **UPPERCASE** hex (matches `md5(plate_N.gcode)`
case-insensitively — confirmed on a real petg-cube). `plate_N.json` carries
`bed_type` and `filament_colors` (`#RRGGBB`). `bambu job start --dry-run` and the
`--expect-md5`/`--expect-plate` guards download the on-printer file over FTPS and
inspect it (we compute the md5 from the gcode bytes — authoritative — and treat
the sidecar as a cross-check). The `project_file` `md5` field is still sent **`""`**
(the observed-good value; sending a computed md5 is untested on a healthy SD card
— see open questions). **[observed]**

To start one: `print.project_file` with `url = ftp:///<dir>/<file>.gcode.3mf`,
`param = Metadata/plate_N.gcode`, and the LAN ids set to `"0"`. A real print was
started this way from `/model` with a **space-containing** url and `md5 = ""`
(skip) — both accepted: `ftp:///model/Bed scraper by JernejP.gcode.3mf`.
**[observed]**

`print.gcode_file` (raw on-printer `.gcode`, e.g. a `*_plate_1.gcode`) was
**rejected** on the A1 mini (`result: "fail", reason: "error string"`) across
every param form tried (`/cache/…`, basename, short no-space name, `+url`).
**But this test was confounded by the failing SD card** (all file reads were
unreliable at the time), so whether `gcode_file` is genuinely unsupported on the
A1 is **inconclusive** — retest on a healthy SD card before concluding. We do
**not** register a "gcode_file unsupported" quirk. **[observed, inconclusive]**

### Telling an ACK from a report

Both wear the same envelope — `{"print": {…}}` — and the observed ACK carries
**no `command` key at all**:

```
report : { "print": { "command": "push_status", "msg": 1, "mc_percent": 41 } }
ack    : { "print": { "sequence_id": "1", "param": "G28", "result": "success", … } }
```

So `result` is the discriminator, not a missing `command`: some deltas omit
`command` too. Anything that merges reports into cached state (`ReportState`, and
the emulator's `UpstreamCache`) has to skip ACKs, or `result`/`reason`/`param`
end up spliced into the cached `print` object and travel with every snapshot
built from it afterwards. **[observed]**

## Open ports, and the one that decides whether Studio will talk to you

Scanned on the A1 mini (fw 01.07.02.00) on 2026-08-09. **[observed]**

| port | state | what it is |
|---|---|---|
| 322 | closed | RTSPS — X1 only; the A1 uses 6000 |
| 990 | open | implicit FTPS |
| **3000** | **open** | plain-TCP device probe |
| **3002** | **open** | the same probe over TLS |
| 6000 | open | camera stream |
| 8883 | open | LAN MQTT |

**3000/3002 were missing from these notes entirely, and they are load-bearing.**
Bambu Studio's "add printer by IP" dialog probes one of them *before* it opens
MQTT, and abandons the attempt if the probe fails — so a device that serves
8883 perfectly is still unreachable that way. The failure is invisible from the
server side: a refused SYN leaves nothing in a log or in `ss`. Studio reports it
as "Failed to publish login request", where "login" is the probe's JSON key and
not an account login. Neither port answers unprompted; the client speaks first.

### The probe itself

Captured with `tcpdump` on 3000 while Studio added the printer **[observed]**:

```text
→ a5 a5 3a 00 {"login":{"command":"detect","sequence_id":"20004"}} a7 a7
← a5 a5 b5 00 {"login":{"command":"detect","sequence_id":"20004",
               "id":"0309FA432200488","model":"N1","name":"3DP-030-488",
               "version":"01.07.02.00","bind":"free","connect":"lan",
               "dev_cap":1}} a7 a7
```

`a5 a5` magic, a **u16 little-endian length that counts the whole frame** —
framing included, so 0x3a = 58 for a 52-byte payload, not 52 — then the JSON,
then `a7 a7`. Getting the length's meaning backwards produces a frame that is
silently ignored rather than rejected. One exchange per connection, then the
printer closes; an unrecognised command gets silence, not an error.

`bind` and `connect` are the fields that decide the outcome: Studio refuses a
device reporting `cloud`, and refuses one already `occupied`. A relay must
therefore **not** pass those two through from the printer — the printer may well
say `occupied`, since the relay itself is what is occupying it, and forwarding
that would make Studio refuse the relay exactly when it is working. Identity —
`id`, `model`, `name`, `version` — should be passed through, being facts about
the machine rather than the relay.

## TLS, as the printer actually presents it

Identical certificate on 8883 and 3002 **[observed]**:

- **RSA-2048**, `sha256WithRSAEncryption`, X.509 **version 1**
- `subject=CN=<serial>`, `issuer=C=CN, O=BBL Technologies Co., Ltd, CN=BBL CA`
- valid 2024-03-25 → 2034-03-23 (10 years, not a sentinel range)
- **two certificates are sent**, leaf plus CA — not a bare self-signed leaf
- negotiates TLS 1.2, `ECDHE-RSA-AES256-GCM-SHA384`, peer signature
  `rsa_pkcs1_sha256`

The key type matters to anything impersonating a printer: `ECDHE-RSA` requires
an RSA key, so an ECDSA certificate cannot satisfy a client that offers only the
RSA suites, however willing it is to skip verification.

## Emulating the printer (`bambu serve --emulate`)

`serve` can present the printer's own LAN interface — MQTT over TLS on 8883,
`bblp` + the access code, `device/{serial}/report` and `.../request` — and relay
to the real machine over the one connection it already holds. What a client
needs, in the order it asks for it:

- **TLS — and "every client must be skipping verification" is false.** That was
  the reasoning here, from the printer's own certificate being unverifiable
  (self-signed, X.509 v1, CN = the serial). `rumqttc` and a hand-rolled stdlib
  client do accept a v3 ECDSA certificate with CN = the serial. **Bambu Studio
  does not**: it verifies against the CAs it ships and drops the connection with
  a TLS `UnknownCA` alert before a byte of MQTT is exchanged. Nothing generated
  locally can chain to those CAs, so Studio can only be made to accept a relay by
  trusting its certificate explicitly (`tools/trust_relay_in_studio.sh`).
  **[observed]**

  What does the verifying is not the Studio binary but
  `libbambu_networking.so`, a closed-source plugin Studio downloads into
  `~/.config/BambuStudio/plugins`. It embeds no CA — it exports
  `bambu_network_set_cert_file` and is handed one — and the only printer CA
  bundle on a normal install is `resources/cert/printer.cer` (BBL CA, BBL CA2
  RSA, BBL CA2 ECC). Appending a self-signed certificate there is enough:
  OpenSSL takes an exactly-matching self-signed certificate in the store as a
  trust anchor, so no separate CA is needed. **[observed]**

  Which is why the relay's certificate is **kept on disk** and reused across
  restarts (`<config>/emulate/<serial>.cert.pem`). A pin is worth nothing
  against an identity that is reinvented every start. Its validity is a plain
  ten years — rcgen's default of 1975–4096 looks like no real certificate and
  invites a client to refuse it on dates alone. **[observed]**
- **The detect probe, before anything else.** Studio knocks on 3000/3002 first
  and never reaches MQTT if nothing answers, so the relay serves both — proxying
  the enquiry to the real printer and rewriting only `bind`/`connect` (see
  above). `--emulate-no-detect` turns it off; a client already pointed at the
  relay keeps working, but a new one cannot add it by IP.
- **`pushall`.** Answerable from cached merged state: the reply is a
  `push_status` with `msg: 0` and the printer's own `sequence_id` (a pushall
  response is *not* an echo — see above), and the client cannot tell it came from
  a cache. This is what lets N clients poll without the printer seeing any of it.
- **Two clients, one counter.** Every client numbers its commands from `"1"`, so
  a relay forwarding ids verbatim lets one client match another's ACK to its own
  command. Renumbering on the way out and restoring on the way back is what keeps
  them apart; the printer only ever sees ids the relay allocated.
- **FTP too, or a print can't be sent.** Studio uploads to FTPS:990 before
  `project_file`, so the relay answers FTP as well (store-and-forward through the
  same client the CLI uses). Two things a client notices: the data connection
  must be closed with a TLS **close_notify** — Python's `ftplib` unwraps its TLS
  layer after an upload and reports "unexpected EOF in violation of protocol" if
  the socket is merely dropped — and `LIST` output should be the printer's own
  lines, since re-rendering them means inventing the timestamps a parsed entry
  drops. **[observed against `ftplib` and `suppaftp`]**
- **A relay must be able to say "gone".** The printer pushes a delta every ~2 s
  unprompted, so silence is the signal; a relay that reconnects quietly while
  still answering reads from cache shows a client a print that stopped an hour
  ago. There is no "offline" message in this protocol — dropping the TCP
  connection is the only thing every client already reads that way, so the relay
  gives up after 30 s of silence and hangs up.
- **Subscriptions must be matched as MQTT filters, not strings.** A client
  subscribing `device/+/report` means this printer's report topic; refusing it
  leaves a healthy-looking connection that never delivers anything.
- **Relay everything the capability table says works**, including `RNFR`/`RNTO`
  and `MKD`/`RMD`. Uploading to a temp name and renaming it into place is a
  common client idiom, so a relay that refuses rename breaks a send the printer
  itself would have completed.
- **The data connection must come from the control connection's host.** The PASV
  port is open to the whole network for as long as it exists and the first
  connection wins it: unchecked, a LAN peer with no access code can race a
  `STOR` and choose the bytes the relay then uploads to the machine.
- **What is missing.** SSDP is deliberately not answered: the real printer
  announces the same serial on the same LAN, and a second announcement would
  just race it.
- **Unverified:** whether firmware round-trips an arbitrary `sequence_id` string
  untouched. A relay that renumbers requests should keep its ids below 2^31 in
  case the id is parsed as a 32-bit integer somewhere — an echo that comes back
  changed can never be matched to the command it answers.

### Bambu Studio through the relay, end to end **[observed]**

With the detect probe answered and the certificate trusted, Studio connects and
works. On the A1 mini, 2026-08-09:

- Studio attaches as client id `studio_client_id:<4 hex>`; the relay logs it like
  any other client.
- **Reads** arrive, and a `bambu status` from the CLI runs *at the same time* —
  two clients, and the printer still sees exactly one connection. That is the
  whole feature, and it is only observable from outside: every in-process test
  would pass just as well against a relay that opened one upstream per client.
- **Control relays too**: a homing command issued from Studio reached the machine
  and it moved. That exercises the sequence rewriting against a client nobody
  here wrote — Studio numbers its own commands from `"1"`, exactly the collision
  the rewriter exists to prevent.
- **Sending a print works, and the relay carries it once it stops saying
  otherwise.** Studio uploaded sliced files straight to the printer's own
  address on 990 while its MQTT session ran through the relay, and did the same
  for the camera. That was recorded here as "Studio bypasses the relay by
  design". **It was not.** See below: the relay was handing out the printer's
  address in every report. **[observed]**
- **The camera substitution reaches Studio.** With the address corrected, the
  frame header written the way other readers write it, and 720p baseline JPEG,
  Studio opens the relay's camera port, authenticates, and holds the stream —
  displaying a camera that is not the printer's. **[observed 2026-08-09]**

### The address in the report is an instruction to leave **[observed]**

`print.net.info[].ip` is a `u32` holding the printer's own LAN address
little-endian: `50374848` is `192.168.0.3`. Bambu Studio reads it and uses it
for **everything except MQTT** — the chamber camera on 6000 and the FTP upload
on 990 both go there, whatever address the user typed to add the printer.

So a relay that forwards reports unchanged is telling every client to go round
it. `bambu serve --emulate` rewrites the field to its own address
(`--emulate-advertise <IP>`, required when binding to `0.0.0.0`, which names no
address).

Two things worth keeping about how this was found, because both cost hours:

- **It hides from a text search.** Grepping a captured report for `"192.168"`
  finds nothing, because the address is a number. The conclusion drawn from that
  — "the relay leaks no address" — then survived several rounds of debugging and
  produced a confident, wrong note in this file about Studio's design.
- **One address, one relay.** The report has room for the addresses the printer
  has, and the relay must claim one of them. A relay reachable at both
  `127.0.0.1` and a LAN address cannot advertise both, so it cannot serve a
  local client and a remote one at once. There is no fix inside this protocol.

### What makes a client open a liveview **[observed]**

Serving the camera port is not enough on its own:

- `ipcam.ipcam_dev` must be `"1"`. The A1 mini here reports `"0"` honestly — its
  built-in camera is physically dead — and a client reading that never attempts
  a connection. The relay rewrites it, but only when a camera is substituted.
- `ipcam.mode_bits` and `ipcam.tutk_server` have to be present. A synthetic
  printer whose `ipcam` had only `ipcam_dev`, `ipcam_record`, `resolution` and
  `timelapse` was never asked for a liveview at all; adding the other two
  changed that.

### The camera frame header **[spec, not observed here]**

Four little-endian `u32`s: payload length, `0`, `1`, `0`, then the JPEG. Only
the length is confirmed against hardware — this crate's client has always read
16 bytes and used the first four. The rest is what published readers of this
stream write, adopted after twelve zeros produced a stream Studio dropped after
about a second.

Frames themselves: complete SOI…EOI, **baseline** JPEG — the plugin's dimension
scanner looks for SOF0, so a progressive SOF2 is invisible to it — and 1280x720
is what OpenBambuAPI records for A1/P1-class streams. Both the header and the
frame format changed together in the run that first worked, so which of them
mattered is **not established**.

Studio's "LAN Connection Failed" is generic: it appears whenever liveview fails
to reach a playing state, and says nothing about TLS, authentication or MQTT.
When a client gives up on a stream, the useful evidence is how far it got, which
is why the relay logs the frame count on the way out.


### Do not date a file by what the printer says **[observed]**

The printer stamps FTP-uploaded files with a clock that is not the wall clock. A
file uploaded through the relay at 2026-08-09 03:36 local came back as

```
MDTM /relay-upload-probe.txt -> 20260618015348      (2026-06-18 01:53:48)
```

and every 3mf on the card carries a date in that same June cluster, whenever it
was actually sent. This is not a stopped clock: files the *firmware* writes
itself — `/image`, `/logger` — carry correct current timestamps, and `MDTM`
reports those accurately. It is specifically what the FTP server records for an
upload.

Anything asking "did this arrive recently?" has to use something else. Directory
order works: `NLST` lists in creation order, so a file of known age placed on the
card locates everything around it.

This cost a wrong conclusion — twice — before an upload of known age was used as
a control. Reading the timestamps was easy, and checking whether they meant
anything was the step that got skipped.

## Version inventory (`info.get_version`)

`{"info":{"sequence_id":"N","command":"get_version"}}` is answered (under
`/info`) with a `module[]` array — one entry per hardware/software component,
each `{name, hw_ver, sw_ver, product_name, …}`. The **`ota`** module's `sw_ver`
is the printer's user-facing **firmware** version (what the capability registry
keys on). On our A1 mini: `ota` sw_ver `01.07.02.00` (product_name `Bambu Lab A1
mini`), `esp32` hw `AP05`, and `ams_f1/0` hw `AMS_F102` product_name `AMS Lite`.
`bambu info` reads this and resolves `(model, firmware)` capabilities.
**[observed]** (fixture `tests/fixtures/get_version-a1mini.json`).

## Camera / timelapse settings (`ipcam` node, `camera.ipcam_timelapse`)

The report's `print.ipcam` object carries the camera/timelapse settings, e.g.
`{"timelapse":"disable","ipcam_record":"enable","resolution":"1080p",
"tutk_server":"disable","mode_bits":3}`. The `timelapse` field is the printer's
**actual** timelapse setting. **[observed]**

`camera.ipcam_timelapse` toggles it:
`{"camera":{"command":"ipcam_timelapse","control":"enable","sequence_id":"N"}}`
(`control` = `enable`/`disable`). Verify like the chamber light — read back
`ipcam.timelapse`, not just the ACK (a faulty/absent camera may ACK but not take
effect). **[spec]** — shape is OpenBambuAPI-derived; **not device-confirmed**,
because this unit's built-in camera is hardware-dead (front-cover FPC). Recorded
videos land in FTPS `/timelapse`. The "smooth/cinematic" per-layer-park look is
produced by the **slicer's** timelapse gcode, not by a printer command.

> Because the built-in camera can't capture here, `bambu timelapse capture`
> drives an **external** camera instead: it watches the LAN report and runs a
> user-supplied capture command (argv, no shell) on each new `layer_num`. Pure
> orchestration — the printer's own layer events are the trigger.

## AMS commands (`print.ams_*`)

Derived from the OpenBambuAPI spec; **[spec]** — not yet confirmed on this unit's
AMS Lite (we don't issue physical AMS ops unattended). All are `print` category:

- `ams_control` `{param: "resume"|"reset"|"pause"}` — basic AMS control.
- `ams_change_filament` `{target, curr_temp, tar_temp}` — change the loaded
  filament (target tray; old/new nozzle temps). **Physically moves filament.**
- `ams_user_setting` `{ams_id, startup_read_option, tray_read_option}` — RFID
  read options.
- `ams_filament_setting` `{ams_id, tray_id, tray_info_idx, tray_color (hex
  RRGGBBAA), nozzle_temp_min, nozzle_temp_max, tray_type}` — set a tray's
  filament profile. Its effect should appear in `ams.ams[].tray[]`.

The CLI gates `ams change` behind `--confirm` + idle + `--dry-run`, and treats
all of these as **ACK-verified** (the ACK confirms acceptance; the physical
effect is slow/unobserved). Use `tools/capture_report_delta.py` during a real AMS
op to observe the report changes and upgrade these from [spec] to [observed].

### AMS only arrives in the full pushall, never as a partial delta **[observed]**

Captured over 180 s while an AMS-Lite slot was physically pulled and reinserted:
**0 of 65 autonomous deltas carried `ams`** (they only changed `wifi_signal` /
`nozzle_temper` / `bed_temper`). The `ams` object — the full `ams.ams[].tray[]`
array, 4 trays with all fields — appeared only in the `pushall` snapshot (a quick
reseat also left the tray fields unchanged). So the A1 mini does **not** send
partial tray-array deltas: the report engine's wholesale array replacement is
correct here, and `status`/`watch` (which re-pushall) always get the full AMS.
This settled the deferred "merge AMS tray arrays by index" question — not needed
on the A1 mini. **Confirmed during an active 2-colour print** (a real red→black
filament swap at layer 3): of 325 report messages, the `ams` **deltas carried only
scalar keys** (`tray_now`, `tray_pre`, `tray_tar`, `version` — `tray_now` went
255→`0`(red)→`3`(black) across the swap), while the `ams.ams[].tray[]` **array
appeared only in full pushalls**, never as a partial delta. So even mid-print the
tray array is sent whole — wholesale replacement is correct; the swap itself is
tracked by the `tray_now`/`tray_pre`/`tray_tar` scalars. **[observed]**

## Errors: `print_error` is a separate channel from HMS

A device fault can surface via **`print_error`** (a single 32-bit code under
`/print`) entirely independently of `hms[]`. A failing A1 mini SD card reported
`print_error = 0x0500C010` (module `0x05` = mainboard/storage) while `hms` was
`[]`. So a status view must surface `print_error` in its own right; rendered as
`0x{:08X}`. `sdcard: true` means a card is *present*, not that it is healthy.
We don't bundle a `print_error`→text table (same rationale as HMS); see
[Code descriptions](#code-descriptions-from-bambus-own-table). **[observed]**

## Reboot (undocumented but accepted)

`{"system":{"command":"reboot","sequence_id":"N"}}` is **not** in the
OpenBambuAPI spec, but the A1 mini **accepts and acts on it**: after sending,
MQTT:8883 (and every other port) dropped and the printer restarted, returning
~1–2 min later. No ACK is observed — the connection just drops — so verify by
reconnection, not by an ACK. **[observed]**

Two caveats, both observed when we used it to recover a wedged SD mount:

- The printer may rejoin via DHCP on a **different IP** than before. A static
  lease / DHCP reservation avoids this; otherwise see
  [SSDP announcements](#ssdp-announcements) to find it again.
- A reboot **clears the stale `print_error`** (`0x0500C010`) and idle reads work
  again — but on a genuinely failing SD card the fault **recurs on the next
  large read**: a print attempt set `0x0500C010` again and never started. So
  reboot is a *transient* clear, not a fix; a recurring `0x0500C010` means the
  SD card needs reseating/reformatting/replacing.

## FTP capabilities (implicit-FTPS, port 990)

Probed on the real A1 mini. `RETR` backs `bambu file download` / `bambu timelapse
get` — verified byte-identical on a real `*.gcode.3mf`. **[observed]**

| command | works? | notes |
| --- | --- | --- |
| `LIST` | ✓ | full `UNIX L8` listing (perms, size, `Mon DD HH:MM` date) |
| `NLST` | ✓ | names only (`bambu file ls`) |
| `SIZE` | ✓ | byte size (e.g. `92763`) |
| `MDTM` | ✓ | mtime, e.g. `20260613181134` |
| `RETR` | ✓ | **whole-file only** (see `REST`) |
| `STOR` | ✓ | upload |
| `DELE` | ✓ | delete |
| `RNFR`/`RNTO` | ✓ | rename (control-channel only) |
| `MKD` / `RMD` | ✓ | mkdir / rmdir |
| `SYST` | ✓ | `215 UNIX Type: L8` |
| `FEAT` | ✗ | `502 no-features` |
| `REST` | ✗ | `502` — **no resume / no ranged reads**, so RETR can't seek |

Implication for a would-be **FUSE** mount: directory + metadata ops are fully
covered (`LIST`/`SIZE`/`MDTM`), as are create/delete/rename/mkdir. The one gap is
`REST`: no random access, so `read`/`write` must be **whole-file** (cache on open,
write on close) — fine for managing `.3mf`/timelapse files, not for partial I/O.

## SSDP announcements

The A1 mini broadcasts an SSDP `NOTIFY` every few seconds, arriving on UDP
**2021** from source port 1900 (`tests/fixtures/ssdp-notify-n1.txt`). `Location`
is the bare IP (not a URL), `USN` is the serial, and vendor headers carry
`DevModel.bambu.com` (`N1`), `DevName`, `DevConnect` (`lan`), `DevBind`
(`free`), `DevVersion`, `DevSignal` (dBm). The `USN` line ends in a bare LF
while every other line ends in CRLF. **[observed]**

Nothing in it is authenticated, so `bambu discover` only reports where a serial
claims to be; `--update-profile` writes that address into the profile whose
serial matches, and only when asked. A connection that fails at the network
level (refused, no route, timeout) exits 7 with a hint to run it. Listening
uses `SO_REUSEADDR`/`SO_REUSEPORT` so it works while Bambu Studio holds the
port. `serve --emulate` sends no announcements (see `server/emulate.rs`).

## HMS decode

`hms[]` entries are `{attr, code}` 32-bit ints. Format
`HMS_AAAA_BBBB_CCCC_DDDD` with `AAAA=attr>>16`, `BBBB=attr&0xFFFF`,
`CCCC=code>>16`, `DDDD=code&0xFFFF`; skip entries with a zero `attr` or `code`.
`severity = code>>16`; `module = (attr>>24)&0xFF` (0x03 MC, 0x05 mainboard,
0x07 AMS, 0x08 toolhead, 0x0C XCAM/LiDAR — X1-only). Severity *labels* are
unresolved (pybambu vs wiki conflict), so we expose the raw value. Code text
comes from Bambu's own table read at run time, not a bundled one. **[spec]**
(worked example `HMS_0300_0100_0001_0007` confirmed against the wiki).

## Code descriptions from Bambu's own table

Bambu publishes a code→text table for both channels, and Bambu Studio caches it
as `<config>/BambuStudio/hms/hms_<lang>_<device>.json`:
`data.device_hms.<lang>[]` (16-hex `ecode` = `attr` and `code`) and
`data.device_error.<lang>[]` (8-hex `ecode` = `print_error`), each row
`{ecode, intro}`. `<device>` is a per-model key — the A1 mini's file is `_030`,
matching the first three characters of its serial — so a Studio that has seen
several models holds several files. **[observed]**

The table is not a clean map: some codes appear more than once with different
text (400 such codes in the A1 mini's HMS section), so every distinct text is
kept and shown. Module byte `0x12`, still unnamed above, is mostly worded
"AMS lite" there but not exclusively. **[observed]**

`bambu` reads this file at run time (`--hms-db PATH`, otherwise Studio's cache
for the profile's serial) and adds `descriptions` to `hms[]` and `error`; it is
never copied into this repository.

## Open questions

- Is `print.gcode_file` genuinely unsupported on the A1 mini, or did the failing
  SD card cause the rejection? Retest on a healthy SD card.
- Does `project_file` require a matching `md5` on a healthy SD card, or is `""`
  (skip) always accepted? (We only got to confirm the ACK; the SD fault stopped
  the print before it ran.)
- Camera TCP:6000 handshake details on the A1; per-AMS-variant codes.
- `home_flag` bit layout (which bit = which axis).
