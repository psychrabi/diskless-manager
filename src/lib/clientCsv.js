import { clientSchema } from "@/schema";

export const CLIENT_CSV_FIELDS = ["name", "mac", "ip", "group", "image", "snapshot", "persistence", "enabled"];
const formulaPrefix = /^[=+\-@\t\r\n']/;
export const CLIENT_CSV_MAX_BYTES = 1024 * 1024;
export const CLIENT_CSV_MAX_ROWS = 1000;

export function clientGroupMap(groups) {
  return new Map(groups.flatMap((group) => group.client_ids.map((id) => [id, group])));
}

export function exportClientCsv(clients, groups) {
  const memberships = clientGroupMap(groups);
  const rows = clients.map((client) => [
    client.name, client.mac, client.ip, memberships.get(client.id)?.name,
    client.master, client.snapshot, client.keep_writeback !== false, client.enabled !== false,
  ]);
  const header = CLIENT_CSV_FIELDS.join(",") + "\r\n";
  const encoder = new TextEncoder();
  const parts = [];
  let part = header;
  let count = 0;
  let bytes = header.length;
  for (const row of rows) {
    const line = row.map((value) => {
      const cell = String(value ?? "");
      return '"' + (formulaPrefix.test(cell) ? "'" : "") + cell.replaceAll('"', '""') + '"';
    }).join(",") + "\r\n";
    const size = encoder.encode(line).length;
    if (header.length + size > CLIENT_CSV_MAX_BYTES) throw new Error("A client exceeds the CSV size limit.");
    if (count === CLIENT_CSV_MAX_ROWS || bytes + size > CLIENT_CSV_MAX_BYTES) {
      parts.push(part);
      part = header;
      count = 0;
      bytes = header.length;
    }
    part += line;
    count++;
    bytes += size;
  }
  parts.push(part);
  return parts;
}

function parseCsv(text) {
  const rows = [];
  let row = [];
  let cell = "";
  let state = "start";
  text = text.replace(/^\uFEFF/, "");
  for (let i = 0; i < text.length; i++) {
    const char = text[i];
    if (state === "quoted") {
      if (char !== '"') cell += char;
      else if (text[i + 1] === '"') {
        cell += '"';
        i++;
      } else state = "closed";
    } else if (char === "," || char === "\r" || char === "\n") {
      row.push(cell);
      cell = "";
      state = "start";
      if (char !== ",") {
        rows.push(row);
        row = [];
        if (char === "\r" && text[i + 1] === "\n") i++;
        if (rows.length > CLIENT_CSV_MAX_ROWS + 1) throw new Error("CSV exceeds 1,000 data rows.");
      }
    } else if (state === "start" && char === '"') {
      state = "quoted";
    } else {
      if (state === "closed" || char === '"') throw new Error(`Invalid quoting in CSV record ${rows.length + 1}.`);
      cell += char;
      state = "plain";
    }
  }
  if (state === "quoted") throw new Error(`Unclosed quote in CSV record ${rows.length + 1}.`);
  if (row.length || state !== "start") rows.push([...row, cell]);
  if (rows.length > CLIENT_CSV_MAX_ROWS + 1) throw new Error("CSV exceeds 1,000 data rows.");
  return rows;
}

const identities = {
  name: (value) => value.trim().toLowerCase(),
  mac: (value) => value.replaceAll(/[:-]/g, "").toLowerCase(),
  ip: (value) => value,
};

export function previewClientCsv(text, clients, groups, images, imageRecords, targetPrefix) {
  if (new TextEncoder().encode(text).length > CLIENT_CSV_MAX_BYTES) throw new Error("CSV exceeds 1 MiB.");
  const [header, ...records] = parseCsv(text);
  if (header?.length !== CLIENT_CSV_FIELDS.length || new Set(header).size !== CLIENT_CSV_FIELDS.length ||
      !CLIENT_CSV_FIELDS.every((field) => header.includes(field))) {
    throw new Error(`Expected CSV columns: ${CLIENT_CSV_FIELDS.join(", ")}.`);
  }
  const parsed = records.map((cells) => Object.fromEntries(header.map((field, index) => {
    const cell = cells[index] ?? "";
    // Undo the spreadsheet escape emitted by the exporter.
    return [field, cell.startsWith("'") && formulaPrefix.test(cell.slice(1)) ? cell.slice(1) : cell];
  })));
  const existing = {};
  const counts = {};
  for (const [field, normalize] of Object.entries(identities)) {
    existing[field] = new Set(clients.map((client) => normalize(client[field] ?? "")));
    counts[field] = new Map();
    for (const row of parsed) {
      const key = normalize(row[field]);
      counts[field].set(key, (counts[field].get(key) ?? 0) + 1);
    }
  }

  // Without a snapshot a client boots the image itself, which only one client can do.
  const directUsers = new Map(clients.filter(({ snapshot }) => !snapshot?.trim()).map(({ master, name }) => [master, name]));
  const directRows = new Map();
  for (const row of parsed) {
    if (!row.snapshot) directRows.set(row.image, (directRows.get(row.image) ?? 0) + 1);
  }

  const groupsByName = new Map(groups.map((group) => [group.name, group]));
  const imagesByName = new Map(images.map((image) => [image.name, image]));
  const currentImageStatus = new Map(imageRecords.filter(({ kind }) => kind !== "snapshot")
    .map(({ name, status }) => [name, status]));
  const imageNamesById = new Map(images.map(({ id, name }) => [id, name]));
  const readySnapshots = new Set(imageRecords.filter(({ kind, status }) => kind === "snapshot" && status === "ready")
    .map(({ name, parent_id }) => {
      return name.includes("@") ? name : `${imageNamesById.get(parent_id)}@${name}`;
    }));
  return parsed.map((row, index) => {
    const errors = [];
    if (records[index].length !== CLIENT_CSV_FIELDS.length) errors.push("Wrong number of columns");
    const group = groupsByName.get(row.group);
    if (row.group && !group) errors.push("Unknown group");
    const image = imagesByName.get(row.image);
    if (row.image === "pending") errors.push("Pending enrollment requires the enrollment workflow");
    else if (!image) errors.push("Unknown image");
    else if ((currentImageStatus.get(row.image) ?? image.status) !== "ready") errors.push("Image is not ready");
    const name = row.name.trim();
    if (!(row.snapshot ? /^[a-zA-Z0-9_-]+$/ : /^[a-zA-Z0-9._-]+$/).test(name)) {
      errors.push("Invalid characters in client name for the selected storage");
    }
    if (new TextEncoder().encode(`${targetPrefix}:client.${name}`).length > 223) errors.push("Name is too long for the client iSCSI target");
    const snapshot = row.snapshot && (row.snapshot.includes("@") ? row.snapshot : `${row.image}@${row.snapshot}`);
    if (row.snapshot && (!readySnapshots.has(snapshot) || /^(?:pre-)?super-/i.test(snapshot.split("@").at(-1)) ||
      !image?.snapshots?.some(({ name }) => (name.includes("@") ? name : `${row.image}@${name}`) === snapshot))) {
      errors.push("Snapshot must be a ready release for the selected image");
    }
    if (image && !row.snapshot) {
      if (directUsers.has(row.image)) {
        errors.push(`Image is already used without a snapshot by ${directUsers.get(row.image)}; choose a snapshot`);
      }
      if (directRows.get(row.image) > 1) {
        errors.push("Only one client can use an image without a snapshot; choose a snapshot");
      }
    }
    for (const field of ["persistence", "enabled"]) {
      if (row[field] !== "true" && row[field] !== "false") errors.push(`${field} must be true or false`);
    }
    const validated = clientSchema.safeParse({
      name: row.name.trim(), mac: row.mac, ip: row.ip, master: row.image, snapshot,
      keep_writeback: row.persistence === "true", enabled: row.enabled === "true",
    });
    if (!validated.success) errors.push(...validated.error.issues.map(({ path, message }) => `${path[0]}: ${message}`));
    for (const [field, normalize] of Object.entries(identities)) {
      const key = normalize(row[field]);
      if (!key) continue;
      if (existing[field].has(key)) errors.push(`${field} already registered`);
      if (counts[field].get(key) > 1) errors.push(`Duplicate ${field} in CSV`);
    }
    return { number: index + 2, row, data: validated.data, group, errors };
  });
}
