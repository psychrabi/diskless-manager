# Network driver catalog automation

Status: proposal, 2026-12-10. No code is implemented by this document.

## Context

The network driver catalog is populated only by administrator uploads or by
reports from working Windows clients. Administrators must locate the correct
NIC driver themselves, build a ZIP that satisfies the importer, and upload it.
The catalog already records `provider`, `version`, `hardware_ids`, and
`architectures` per package, so the data model is ready for automated
acquisition; only the acquisition path is missing.

The upstream `lan-ipxe` project solves this on an administrator's Windows
machine with PowerShell scrapers over the Microsoft Update Catalog. Diskless
Manager already exposes that mode through
`tools/win11-pxe/Build-Win11Pxe-Gui.ps1` (`Download catalog drivers` maps to
the builder's `-Drivers` switch), but it requires a Windows host and an
external `lan-ipxe` checkout. The `lan-ipxe` implementation is MIT licensed and
is the reference for the selection and verification rules below; it is not a
library we embed.

This document describes moving that acquisition into the appliance so the
catalog can be refreshed from the server UI with no Windows dependency.

## Current behavior

- Import: `NetworkDriverInjectionPlugin::import_zip`
  (`src-tauri/src/infrastructure/pxe/driver_injection.rs:179`) requires a ZIP,
  extracts it with `unzip`, inspects every INF with
  `inspect_inf_file` (`src-tauri/src/infrastructure/pxe/windows_inf.rs:538`),
  rejects non-network INFs, requires the INF's declared `.cat` to be present
  (`driver_injection.rs:958`), copies the package to `drivers/<uuid>`, saves
  `index.json`, and rebuilds the driver ISO with `xorriso`.
- Catalog writes are per package: `save_catalog` (`driver_injection.rs:541`)
  and `rebuild_media` (`driver_injection.rs:553`) run once per import, so
  importing N packages rebuilds the ISO N times.
- `save_catalog` writes the catalog with `fs::write`, which is not atomic.
- HTTP surface: `GET/POST /api/pxe/network-drivers`,
  `GET /api/pxe/network-drivers/status`, `POST /api/pxe/network-drivers/rebuild`,
  `POST /api/pxe/network-drivers/select`,
  `DELETE /api/pxe/network-drivers/{id}`
  (`src-tauri/src/api/routes.rs:603`).
- Long admin operations already use per-path request timeouts
  (`src-tauri/src/api/routes.rs:111`) and the generic resource lock
  `state.client_mutations.lock_resource(...)`.
- UI: `src/components/NetworkDrivers/index.jsx` has one table and an upload
  card (`:202`); there is no acquisition or "check for updates" action.
- Packaging installs `unzip` nowhere even though ZIP import requires it
  (`packaging/install.sh:24`), and does not install a CAB extractor.

## Upstream mechanics

The catalog is three ordinary HTTPS requests. No API key or SDK is involved.
The request shapes and response fields below were exercised live; the ordering
and pagination constraints come from the upstream scraper's documented
behavior.

| Step | Request | Extracted |
| --- | --- | --- |
| Search | `GET https://www.catalog.update.microsoft.com/Search.aspx?q=<query>` | `goToDetails("<guid>")` update IDs, result count |
| Detail | `GET .../ScopedViewInline.aspx?updateid=<guid>` | `ScopedViewHandler_titleText`, `version`, `versionDate`, arch token, `driverhwIDs` block |
| Download | `POST .../DownloadDialog.aspx` with `updateIDs=[{"size":0,"updateID":"<guid>","uidInfo":"<guid>"}]` | signed `.cab` URL on `catalog.s.download.windowsupdate.com` |

Rules that are load-bearing and must be preserved:

1. **Dual-query union.** HWID queries (`VEN_xxxx&DEV_xxxx`, `VID_xxxx&PID_xxxx`)
   are issued twice, bare and with ` Windows 11`. The catalog returns only the
   first 25 relevance-sorted rows and rejects scripted sort/pagination, so the
   union samples two independent windows. IDs are deduped across the union.
   Name/phrase queries are issued as-is.
2. **Version first, date second.** Selection is highest parsed version, then
   newest catalog date, then preferred-branch rank. Date-first selection picked
   an older Realtek USB package because its catalog row carries a stale 2016
   date.
3. **Two HWID gates.** The catalog page's "Supported Hardware IDs" block is the
   submission's targeting and is checked before download; the extracted INF is
   checked again as ground truth. Both fail closed.
4. **Architecture filter.** `x64` selects `AMD64`; `arm64` selects `ARM64`.
   The catalog exposes no clean architecture field, so the detail page is
   classified by token.
5. **Title exclusions.** Per-device exclusions drop NDIS-only records and
   Bluetooth/UART combo packages (relevant only if WiFi tables are added).

A live run from a Linux host confirmed the chain: an Intel I225 search returned
update IDs, the detail page reported version `2.1.5.12` and a hardware-ID
block, `DownloadDialog.aspx` returned a `.cab`, and the CAB contained
`e2fn.cat`, `e2fn.inf`, and `e2fn.sys` with LZX:21 compression.

## Goals

- Refresh network driver packages from the appliance UI with no Windows host
  and no external checkout.
- Keep one validation path for untrusted packages: downloaded content enters
  through the same limits, path checks, INF inspection, and `.cat`
  requirement as administrator uploads.
- Make a refresh idempotent and auditable: same update never imports twice,
  every imported package records where it came from and what was verified.
- Batch catalog updates so a 15-package refresh rebuilds the ISO once.

## Non-goals

- Graphics driver scraping. The importer rejects non-network INFs, and GPU
  packages are large; the upstream `Get-*GraphicsDrivers.ps1` path stays out.
- Automatic background polling of Microsoft's catalog. The catalog is
  undocumented and has no published API; refresh stays admin-triggered.
- Installing drivers into a live Windows image. That remains the servicing
  workflow's job; this only fills the catalog.
- Replacing client driver reports. Harvested client packages remain the
  authoritative source for unusual hardware.

## Design

### Module layout

Add `src-tauri/src/infrastructure/pxe/catalog/`:

```
mod.rs        CatalogClient: search, detail, download URL, bounded download
html.rs       pure parsers for the three page shapes
vendor.rs     compile-time device tables (no runtime JSON)
select.rs     candidate selection and HWID matching
extract.rs    7z listing, limits, path validation, extraction
```

`infrastructure` owns the protocol and file handling; `application` owns the
orchestration that combines search, selection, verification, and import.

### Catalog client

`CatalogClient` holds a `reqwest::Client` with:

- a fixed user agent that identifies Diskless Manager;
- `redirect::Policy::limited(2)` with a final-host allowlist of
  `catalog.update.microsoft.com` and
  `catalog.s.download.windowsupdate.com`;
- a metadata timeout (60 s) and a download timeout (600 s);
- bounded concurrency of 4 for detail fetches and downloads, driven by
  `futures::stream::iter(...).buffer_unordered(4)` (`futures` is already a
  dependency).

Downloads stream to a temporary file while hashing with the existing `sha2`
dependency. The client aborts when the response exceeds the import limit, so a
malformed content length cannot fill the disk. Enable the `stream` feature on
`reqwest`; the crate is already present.

### HTML parsers

The parsers are pure functions over `&str`, unit-tested against saved
fixtures. Regexes compile once through `once_cell::sync::Lazy` (`once_cell` is
already a dependency). Each parser distinguishes three outcomes:

- expected data found;
- page structurally valid but this record is not a driver (no version or
  date) — skip;
- expected markers absent — return a typed "catalog markup changed" error
  rather than a silent empty result.

That last distinction is the main defense against silent regressions when
Microsoft changes markup.

### Vendor device tables

Compile-time tables, not runtime JSON, so a typo is a build error. Ethernet
first; this mirrors the four upstream NIC shims that matter for boot:

| Vendor key | Devices |
| --- | --- |
| `Intel_Ethernet` | I225, I226, I219, I210, X540, X550, X710, X520 (multi-DEV), E810, IAVF |
| `Realtek_Ethernet` | RTL8125, RTL8126, RTL8127, RTL8168, RTL8153, RTL8156, RTL8157, RTL8159 |
| `Marvell_Ethernet` | AQC1xx (AQC107/AQC113), AQC111U USB. FastLinQ is deliberately absent: the `qend` driver is not on the catalog at all. |
| `Broadcom_Ethernet` | NetXtreme-E 10GBASE-T, NetXtreme-E/C SFP, NetXtreme-E 100G. The catalog tops out at the 2017 `bnxt` release; newer builds are vendor-site only. |

Each entry carries `key`, `label`, `queries`, `hwids`, `title_exclude`, and
`preferred_branches`. WiFi tables (Intel/MediaTek/Qualcomm, ten devices) are a
later opt-in; they use the same code path but are not needed for iSCSI boot.

### Candidate selection

1. Expand each query into its union variants; dedupe.
2. Search, fetch details with bounded concurrency, dedupe update IDs.
3. Filter by accepted architecture, title exclusions, and the pre-download
   HWID gate.
4. Parse the version tolerantly (strip a leading `v`, take up to four numeric
   components, default missing ones to 0); drop unparseable versions with a
   reported reason.
5. Group by `(device_key, architecture)` and select highest version, then
   newest date, then preferred-branch rank.

### CAB acquisition and verification

For each selected package, in `spawn_blocking` for the blocking parts:

1. Skip when the catalog already contains the same `update_id` for that
   device and architecture, or a version greater than or equal to the
   candidate.
2. Resolve the `.cab` URL through `DownloadDialog.aspx`.
3. Download with the size bound and record `sha256`.
4. List the CAB with `7z l -slt`; reject absolute paths, `..` segments,
   symlinks or special entries, more than 4096 entries, or more than 1 GiB
   uncompressed. These mirror `preflight_zip`/`validate_zip_paths`.
5. Extract with `7z x -y -o<staging>`.
6. Inspect every `.inf` with `inspect_inf_file`. Require at least one network
   class INF, require all INFs to be network class (matching the current
   importer), require the declared `.cat`, and require at least one of the
   device's HWID patterns to appear in the parsed INF hardware IDs. Record the
   matching IDs.
7. Hand the verified directory to the batch import path.

`7z` is required because driver CABs use LZX:21, which the pure-Rust `cab`
crate does not decompress. Resolve `7z`, then `7zz`, then `cabextract`, and
fail with an actionable message when none is installed. Add the package to
`packaging/install.sh` and `packaging/diskless-manager.spec`, and add `unzip`
at the same time because ZIP import already requires it.

An optional `osslsigncode` check may run when the tool is present; it must not
be a hard requirement. See the trust model below.

### Batch catalog commit

Refactor the importer so untrusted content still has exactly one validation
path:

```rust
pub fn import_zip(&self, source: &Path) -> Result<NetworkDriverPackage>
pub fn import_extracted(&self, source: &Path) -> Result<NetworkDriverPackage>
pub fn commit_catalog(&self, packages: &[NetworkDriverPackage]) -> Result<()>
```

- `import_zip` becomes `preflight → extract → import_extracted →
  commit_catalog(&[package])` and keeps its current public behavior.
- `import_extracted` performs INF inspection, `.cat` enforcement, copy, and
  catalog-entry construction without saving or rebuilding.
- `commit_catalog` rebuilds the ISO once from the already-copied package
  directories, then writes `index.json` atomically (temporary file plus rename)
  and updates the manifest.

The refactor also fixes two existing inconsistencies:

- a failed media rebuild currently leaves a saved catalog entry pointing at a
  package directory that `import_zip` then deletes; the new order is copy →
  rebuild → save, so a rebuild failure removes the copied package and leaves
  the catalog untouched;
- the refresh path holds `lock_resource("network-driver-catalog")` across the
  whole run, and import/remove/rebuild/select take the same lock so a refresh
  cannot interleave with a manual upload or ISO rebuild.

### Provenance

Add an optional, backward-compatible block to `NetworkDriverPackage`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverProvenance {
    pub source: String,            // "microsoft_update_catalog"
    pub update_id: String,         // catalog GUID
    pub title: String,
    pub catalog_version: String,
    pub catalog_date: String,
    pub cab_url: String,
    pub cab_sha256: String,
    pub vendor_key: String,
    pub device_key: String,
    pub architecture: String,
    pub verified_hardware_ids: Vec<String>,
}

#[serde(default)]
pub provenance: Option<DriverProvenance>,
```

Bump the catalog version to 3. The field is optional, so existing `index.json`
files and entries written by earlier versions load unchanged and simply carry
no provenance.
The frontend can show the source and verification result in the driver table
without changing the API shape.

### API

```
GET  /api/pxe/network-drivers/catalog/devices
POST /api/pxe/network-drivers/catalog/refresh
```

`devices` returns the vendor/device table with the installed version and
`update_id` per device, so the UI can pre-check covered devices.

`refresh` accepts:

```json
{
  "device_keys": ["I225-V", "I226-V"],
  "architecture": "x64",
  "dry_run": false
}
```

`device_keys` is optional and defaults to the enabled device set;
`architecture` is `x64` (default) or `arm64`; `dry_run` performs search,
selection, and verification up to the download step and returns the report
without writing anything.

The handler requires admin, takes the catalog lock, adds its path to
`request_timeout_for` with the 3900 s budget used by the image builders, and
returns:

```json
{
  "acquired": [{
    "device_key": "I225-V", "label": "I225", "architecture": "AMD64",
    "version": "2.1.5.12", "update_id": "0dd94a1b-...",
    "package_id": "3f2c..."
  }],
  "skipped": [{ "device_key": "X520", "reason": "already installed v3.9.58.9101" }],
  "errors":  [{ "device_key": "E810", "reason": "no candidates" }]
}
```

Errors use the shared `code`/`message`/`operation_id`/`details` contract via
`api_error`; the new handlers must not reuse the legacy
`NetworkDriverError { error }` shape.

A refresh is serialized by the lock, so a second concurrent request waits and
then finds every candidate already installed, producing an all-skipped report.

### UI

Add a "Microsoft Update Catalog" card above the upload card in
`src/components/NetworkDrivers/index.jsx`:

- vendor/device checklist fetched from `catalog/devices`, preselected to
  ethernet families that are not yet installed;
- architecture select (`x64` default, `arm64` under an advanced label);
- **Check only** (`dry_run`) and **Download & import** buttons;
- the returned report as acquired/skipped/error rows, with the same
  `Table`/`Card`/`Button` components and toast/confirm patterns already used;
- a note that the operation can take several minutes, consistent with the
  Linux image builder modal.

The existing rebuild and upload actions stay unchanged.

### Packaging

Add `p7zip-full` on Debian, `p7zip` on Fedora and Arch, plus `unzip`, to
`packaging/install.sh` and `packaging/diskless-manager.spec`. `zfs` and
`xorriso` provisioning already establishes the pattern of declaring system
tools the server shells out to.

## Security and trust model

The upstream Windows scraper verifies the CAB's Authenticode signature with
`Get-AuthenticodeSignature`. That check is not available on the appliance, and
the current importer never performed it: it requires the INF's declared `.cat`
to be present and leaves the authoritative signature check to DISM at install
time. The automated path keeps the same boundary and adds:

1. HTTPS only, host allowlist, no cross-host redirects.
2. Hard bounds on entries, uncompressed size, download size, and time.
3. CAB path validation before extraction.
4. HWID match against the catalog page before download.
5. HWID match against the parsed INF after extraction.
6. `.cat` presence, `sha256` recording, and optional `osslsigncode`
   verification when installed.

Downloaded files are only inspected, never executed. A refresh triggered by an
administrator is the only source of traffic; there is no background poller.

## Failure handling

- A per-device failure never aborts the whole run; it becomes an `errors` row.
- Extracted staging directories are removed on any failure and on success.
- A failed single-package import leaves the catalog unchanged; the batch
  commit only runs after all requested packages have been validated, and each
  successfully validated package is included.
- If the ISO rebuild fails during a batch commit, the copied package
  directories are removed, the catalog is unchanged, and the report names the
  failure; the previous catalog and ISO stay usable.
- Skipped packages include a stable reason code so the UI and tests can assert
  behavior without matching prose.

## Test plan

Unit tests, no network:

- search parser: GUID extraction, the unquoted `goToDetails(updateID)`
  definition must not match, result-count parsing;
- detail parser: version, date, architecture classification, HWID decoding
  (`&amp;`), missing-markup error;
- download dialog parser: `.cab` URL extraction and rejection of non-allowlisted
  hosts;
- selection: version-first beats a stale date, branch-rank tiebreak, dedupe
  across union variants, unparseable version drop;
- HWID matching: fail closed on an empty package HWID block, match across
  patterns, no false positive from a sibling device;
- extraction: absolute path, `..`, symlink, entry-count and size limits.

Integration tests, fake HTTP and local files:

- `import_extracted` accepts a catalog-shaped package and rejects a missing
  `.cat` and a non-network INF;
- `commit_catalog` rebuilds once and writes atomically for a multi-package
  batch (assert the xorriso invocation count with a fake binary);
- a failed rebuild leaves the catalog unchanged;
- refresh with a fake catalog client is idempotent on a second run.

One `#[ignore]` live test behind `DISKLESS_CATALOG_LIVE=1` performs a single
Intel search without downloading, so maintainers can detect markup drift
without making CI depend on Microsoft.

Frontend: a component test for the report rendering and the disabled/busy
states; `bun run lint`, `bun run test --run`, and `bun run build` remain the
gates.

## Rollout

1. **Backend, dry run.** Client, parsers, vendor tables, selection, `devices`
   and `refresh` with `dry_run` only. Validates live markup and the selection
   rules without writing to the catalog.
2. **Acquisition.** Download, extraction, verification, batch commit,
   provenance, locking, and packaging. This is the first change that writes
   packages.
3. **UI.** Catalog card, checklist, report, and docs for administrators.

Each phase is independently shippable. Phase 1 is useful on its own as a
"what would change?" check.

## Risks

| Risk | Mitigation |
| --- | --- |
| Microsoft changes catalog markup | Fixture tests and a typed "markup changed" error; the live ignored test flags drift |
| Rate limiting or blocking | Admin-triggered, bounded concurrency, no polling, identifying user agent |
| Catalog has no published API or terms | Low-volume manual refresh only; document the dependency |
| LZX requirement adds a system tool | Resolve three extractors; declare the package in installers |
| Mixed-class CABs (WiFi + Bluetooth) | Title exclusions and the non-network INF rejection report a clear skip |
| Duplicate packages across devices | Dedupe the download queue by `update_id` + architecture before acquiring |
| arm64 packages differ from x64 | Architecture is part of the idempotency key and stored in provenance |

## Open questions

1. Include the WiFi tables in the first release, or ethernet only?
2. Keep an older package for the same device when a newer one is imported
   (rollback), or replace it? The proposal keeps both and dedupes by
   `update_id`.
3. Offer a "check for updates" badge on page load, or only on explicit
   action? The proposal keeps it explicit to avoid surprise traffic.
4. Allow custom HWID queries for NICs missing from the built-in tables?
   Useful, but it widens the input surface; defer until the built-in set
   proves insufficient.
5. Should the refresh write a small last-run summary next to the catalog so
   the UI can show the previous result without re-running? Useful, but not
   required for the first version.

## References

- `src-tauri/src/infrastructure/pxe/driver_injection.rs`
- `src-tauri/src/infrastructure/pxe/windows_inf.rs`
- `src-tauri/src/api/handlers/network_drivers.rs`
- `src-tauri/src/api/routes.rs`
- `src/components/NetworkDrivers/index.jsx`
- `packaging/install.sh`, `packaging/diskless-manager.spec`
- `tools/win11-pxe/Build-Win11Pxe-Gui.ps1`
- `lan-ipxe`: `catalogscrape/CatalogScrape.psm1`, `catalogscrape/*.psd1`,
  `Get-*Drivers.ps1` (MIT)
