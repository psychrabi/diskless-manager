import { describe, expect, it } from "vitest";
import { CLIENT_CSV_MAX_BYTES, CLIENT_CSV_MAX_ROWS, exportClientCsv, previewClientCsv } from "./clientCsv";

const groups = [{ id: "g", name: '=Lab, "west"\r\nFloor 2', client_ids: ["a"] }];
const images = [{ id: "base", name: "tank/base", status: "ready", snapshots: [{ name: "ready" }] }];
const snapshots = [{ parent_id: "base", name: "ready", kind: "snapshot", status: "ready" }];
const prefix = "iqn.2024-01.com.diskless";
const preview = (csv, clients, groups, catalog = images, records = snapshots) =>
  previewClientCsv(csv, clients, groups, catalog, records, prefix);
const client = {
  id: "a", name: "PC0", mac: "00:01:02:03:04:05", ip: "192.0.2.1",
  master: "tank/base", snapshot: "tank/base@ready", keep_writeback: false, enabled: false,
  chap_secret: "never-export",
};
const [header] = exportClientCsv([], []);

describe("client CSV", () => {
  it("round-trips a BOM, CRLF, multiline values and escaped formulas without credentials", () => {
    const [csv] = exportClientCsv([client], groups);
    expect(csv).not.toContain("never-export");
    expect(csv).toContain(`"'=Lab, ""west""\r\nFloor 2"`);
    expect(preview("\uFEFF" + csv, [], groups, images)).toEqual([
      expect.objectContaining({
        group: groups[0], errors: [],
        data: expect.objectContaining({
          name: client.name, snapshot: client.snapshot, enabled: false, keep_writeback: false,
        }),
      }),
    ]);
  });

  it.each(["=", "+", "-", "@", "\t", "\r", "\n", "'"])("escapes the %s prefix", (leading) => {
    expect(exportClientCsv([{ ...client, name: leading + "PC" }], [])[0]).toContain(`"'${leading}PC"`);
  });

  it("marks both sides of file duplicates and checks inventory and row values", () => {
    const csv = header +
      "pc,00-01-02-03-04-05,1.2.3.999,Missing,unknown,,maybe,true\r\n" +
      "PC,00:01:02:03:04:05,192.0.2.1,,tank/base,,false,true\r\n" +
      "another,invalid,192.0.2.3,,tank/base,,false,true";
    const rows = preview(csv, [client], groups, images);
    expect(rows[0].errors).toEqual(expect.arrayContaining([
      "Duplicate name in CSV", "Duplicate mac in CSV", "mac already registered",
      "Unknown group", "Unknown image", "persistence must be true or false", expect.stringMatching(/^ip:/),
    ]));
    expect(rows[1].errors).toContain("ip already registered");
    expect(rows[1].errors).toContain("Duplicate mac in CSV");
    expect(rows[2].errors).toContain("mac: Invalid MAC address");
  });

  it("splits exports on record boundaries at the import limit", () => {
    const clients = Array.from({ length: CLIENT_CSV_MAX_ROWS + 1 }, (_, index) => ({
      ...client, name: `PC${index}`,
    }));
    const parts = exportClientCsv(clients, []);
    expect(parts).toHaveLength(2);
    expect(preview(parts[0], [], [], images)).toHaveLength(CLIENT_CSV_MAX_ROWS);
    expect(preview(parts[1], [], [], images)[0].row.name).toBe(`PC${CLIENT_CSV_MAX_ROWS}`);
  });

  it("rejects unavailable releases and invalid derived target names", () => {
    const [csv] = exportClientCsv([
      { ...client, name: "PC 1" },
      { ...client, name: "PC/1", snapshot: "tank/base@super-draft", ip: "192.0.2.2" },
      { ...client, name: "a".repeat(224), snapshot: "tank/base@pre-super-draft", ip: "192.0.2.3" },
    ], []);
    const catalog = [{ ...images[0], status: "creating", snapshots: ["ready", "super-draft", "pre-super-draft"].map((name) => ({ name })) }];
    const records = [
      { ...snapshots[0], status: "creating" },
      { ...snapshots[0], name: "super-draft" },
      { ...snapshots[0], name: "pre-super-draft" },
    ];
    const rows = preview(csv, [], [], catalog, records);
    expect(rows[0].errors).toContain("Image is not ready");
    for (const row of rows) expect(row.errors).toContain("Snapshot must be a ready release for the selected image");
    expect(rows[0].errors).toContain("Invalid characters in client name for the selected storage");
    expect(rows[1].errors).toContain("Invalid characters in client name for the selected storage");
    expect(rows[2].errors).toContain("Name is too long for the client iSCSI target");
  });

  it("flags rows that share an image without a snapshot, in the file or with a client", () => {
    const row = (number, snapshot) => `pc${number},00:01:02:03:04:1${number},192.0.2.1${number},,tank/base,${snapshot},false,true\r\n`;
    const conflict = "Only one client can use an image without a snapshot; choose a snapshot";
    const shared = preview(header + row(1, "") + row(2, "") + row(3, "ready"), [], []);
    expect(shared.map(({ errors }) => errors)).toEqual([[conflict], [conflict], []]);
    expect(preview(header + row(1, ""), [client], [])[0].errors).toEqual([]);
    expect(preview(header + row(1, ""), [{ ...client, snapshot: null }], [])[0].errors)
      .toEqual(["Image is already used without a snapshot by PC0; choose a snapshot"]);
  });

  it("enforces quoting and limits before preview", () => {
    expect(() => preview(header + '"unfinished', [], [], [])).toThrow("Unclosed quote");
    expect(() => preview(header + '"quoted"bogus', [], [], [])).toThrow("Invalid quoting");
    expect(() => preview("a".repeat(CLIENT_CSV_MAX_BYTES + 1), [], [], [])).toThrow("1 MiB");
    expect(() => preview(header + "\n".repeat(CLIENT_CSV_MAX_ROWS + 1), [], [], [])).toThrow("1,000");
  });
});
