# Windows servicer: console/service and GUI split

Status: Phase 1 and Phase 2 are implemented and verified by the checks below.
Phases 3–4 remain; the hardware item in Phase 5 is still open.

## Context

`tools/windows-servicer` is a single Rust crate that produces one executable.
The server invokes that executable over SSH for image and volume servicing
(protocol version 5), and prepared Windows images register it as the one-shot
`DisklessManagerReporter` service. The same executable also opens an egui
window when started with no arguments.

That shape cannot host a persistent agent: the GUI and the service share one
binary, there is no service lifecycle management, and the only service the
helper knows how to run is the one-shot boot reporter. This plan keeps the
existing protocols intact and adds a persistent, operator-managed agent.

## Goals

- Split the crate into a shared library, the existing console executable, and a
  separate GUI executable, without renaming or moving the console executable.
- Add a persistent `DisklessManagerAgent` Windows service with install,
  uninstall, start, stop, restart, status, and run commands.
- Keep the one-shot `DisklessManagerReporter` service and the `report-service`
  verb unchanged for prepared images.
- Keep server protocol version 5 and every existing CLI verb and JSON contract
  unchanged.

## Non-goals

- No local IPC or network listener in this phase. The GUI controls the service
  through the Windows service control manager.
- No rewrite of the egui GUI as WinForms or PowerShell.
- No install of the persistent agent into prepared images.
- No change to `src-tauri` servicing protocol or server scheduling.

## Decisions

- **Crate shape.** `src/lib.rs` owns the modules and shared contracts;
  `src/main.rs` is the console binary; `src/bin/diskless-windows-servicer-gui.rs`
  is the GUI binary. Both binaries call into the library so the capability
  payload cannot drift.
- **Feature flags.** `default = ["gui", "service"]`; `gui` implies `service`
  because the operator window controls the agent; `winpe` keeps only
  `windows-servicer`, so the WinPE build stays small and has no service code.
- **Console behavior.** Running the console executable with no arguments still
  opens the GUI, so double-click and `install-client.ps1` shortcuts keep
  working.
- **Service name.** `DisklessManagerAgent` is new and separate from
  `DisklessManagerReporter`. Uninstall logic treats them separately.
- **Service account.** LocalSystem with delayed automatic start. Optional
  installation is opt-in through the installer switch; nothing is enabled by
  running the binary.
- **Service configuration.**
  `C:\ProgramData\Diskless Manager\service.json` with `report_config`,
  `report_on_start`, and `report_interval_minutes` (default 360, `0` disables
  periodic reports after the start report). `service install` preserves values
  it does not override.
- **Status contract.** `service-status.json` beside the service configuration
  records the last report time, result, error text, and next report time for
  operators and the GUI. It is diagnostic data; an unreadable or partial file
  is ignored rather than fatal.
- **Installation verification is rejected in service mode.** That report path
  can shut the machine down, which is wrong for an unattended agent. The
  one-shot report path keeps the capability.
- **No new dependencies.** The service host and SCM calls use the existing
  `windows-sys` dependency; configuration and status use `serde_json` and
  `tempfile` already in the crate.

## Phase 1: crate split

- [x] Move module declarations, constants, capabilities, and shared JSON/stdio
      helpers from `src/main.rs` into `src/lib.rs`.
- [x] Move command dispatch and its argument parsers into `src/cli.rs`.
- [x] Replace `src/main.rs` with a thin launcher for `cli::run()`.
- [x] Add `src/bin/diskless-windows-servicer-gui.rs` with the Windows GUI entry
      point and a clear error on non-GUI builds.
- [x] Declare both binaries in `Cargo.toml`, keep
      `default-run = "diskless-windows-servicer"`, and keep the console
      filename unchanged.
- [x] Keep every existing verb, stdout JSON shape, exit code, and the
      no-argument GUI launch.

## Phase 2: persistent agent service

- [x] Add `src/service_config.rs`: configuration load/write/validation, status
      record read/write, install option resolution, argument parsing, and the
      `installation_verification` guard. This module stays platform
      independent so its contracts are tested on Linux and Windows.
- [x] Add `src/windows_agent_service.rs`: SCM registration, delayed auto-start,
      description, uninstall, start/stop/restart/status, the service control
      handler, and the report loop.
- [x] Add `src/windows_event_log.rs` and reuse it from the one-shot reporter so
      both services write consistent Application events.
- [x] Add the `service` CLI verb: `install`, `uninstall`, `start`, `stop`,
      `restart`, `status`, `run`.
- [x] Validate the client report configuration at install and at service start;
      refuse `installation_verification = true`.
- [x] Write status after every report and on service stop; log report results to
      `logs\client.log` and the Application event log.

## Phase 3: GUI service panel (pending)

- [ ] Show installed/running state and the last report result.
- [ ] Add Start, Stop, Restart, and Refresh controls.
- [ ] Keep privileged operations (install/uninstall) on the elevated CLI.
- [ ] Never claim the service is running from cached UI state; query SCM.

## Phase 4: installers, images, release (pending)

- [ ] `install-client.ps1 -InstallService`: write the service configuration
      inside the protected data directory, register the service, and register
      the `DisklessManagerAgent` event source.
- [ ] `install.ps1`: copy both executables for worker installs.
- [ ] `uninstall-client.ps1`: stop and delete both services, remove both
      executables, keep or remove data consistently with the existing script.
- [ ] Keep prepared images on the one-shot reporter; do not copy the agent.
- [ ] Release workflow: package and hash both executables; update the client
      bundle.
- [ ] README and `client-report/TESTING.md`: document the opt-in service,
      interval semantics, logs, and uninstall.

## Phase 5: verification

- [x] `cargo fmt --manifest-path tools/windows-servicer/Cargo.toml --check`
- [x] `cargo test --locked --manifest-path tools/windows-servicer/Cargo.toml`
      (125 passed, 2 ignored Windows-only tests)
- [x] `cargo clippy --locked --manifest-path tools/windows-servicer/Cargo.toml --all-targets --all-features -- -D warnings`
- [x] `cargo build --release --locked --manifest-path tools/windows-servicer/Cargo.toml`
      (both executables present)
- [x] `cargo check --target x86_64-pc-windows-gnu --manifest-path tools/windows-servicer/Cargo.toml --all-features --all-targets`
      and the same command with `clippy ... -D warnings`
- [x] `cargo build --locked --manifest-path tools/windows-servicer/Cargo.toml --no-default-features --features winpe --bin diskless-windows-servicer`
- [ ] Manual hardware check on a disposable Windows client: install, start,
      confirm one report, stop, uninstall, confirm no service or event source
      remains. Hardware behavior is not established by the Linux checks.

### Verification limits

- The service control manager, event log, GUI window, and actual report upload
  were not executed; this host is Linux. The Windows-target type-check and lint
  prove the code compiles against the SCM bindings, not that it behaves on a
  Windows client.
- `install-client.ps1` does not register the agent yet; Phase 4 owns that.
  Until then, register it manually with `service install` from an elevated
  session after `install-client.ps1` has written the client report config.

## Acceptance criteria

- The console executable keeps its name, protocol version, verbs, and output.
- `cargo build` produces `diskless-windows-servicer.exe` and
  `diskless-windows-servicer-gui.exe`.
- The WinPE build produces only the console executable and no service code.
- `service install` registers a delayed automatic LocalSystem service whose
  `ImagePath` points at the console executable and the configured service
  configuration.
- A running service reports on start (unless disabled), then on the configured
  interval, writes status, and stops promptly on a stop request.
- Service mode refuses `installation_verification`.
- Existing reporter tests and installer assertions still pass.

## Risks

- SCM and event-log code compiles only on Windows. Guard it with a cross-target
  `cargo check` and a Windows CI job; the Linux test suite covers parsing,
  configuration, and status-file behavior.
- A service stop during a retrying report waits for the current attempt budget
  (`6` attempts, `10` seconds apart). The control handler sets `STOP_PENDING`,
  and the loop exits as soon as the attempt returns.
- Changing feature defaults can break build commands that pass
  `--no-default-features`. Keep `winpe` self-contained and verify that build.
