import { useState } from "react";
import { Modal } from "@/components/ui";
import { Checkbox } from "@/components/ui/checkbox";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { addClient } from "@/api/modules/clients";
import { setClientGroup } from "@/api/modules/groups";
import { CLIENT_CSV_FIELDS, CLIENT_CSV_MAX_BYTES, previewClientCsv } from "@/lib/clientCsv";
import { checkClientResponse, runClientBatch } from "@/lib/clientBatch";
import { buildClientRequest } from "./ClientForm/clientRequest";
import ClientBatchResults from "./ClientBatchResults";

export default function ClientCsvImport({ clients, groups, images, imageRecords, targetPrefix, onClose, refresh }) {
  const [file, setFile] = useState(null);
  const [busy, setBusy] = useState(false);
  const [acknowledged, setAcknowledged] = useState("");
  const [error, setError] = useState("");
  const [report, setReport] = useState(null);
  const close = () => { if (!busy) onClose(); };
  let preview = [];
  let previewError;
  if (file && !report) {
    try {
      preview = previewClientCsv(file.text, clients, groups, images, imageRecords, targetPrefix);
    } catch (error) {
      previewError = error.message;
    }
  }
  const valid = preview.filter(({ errors }) => !errors.length);

  const atRisk = valid.filter(({ data, group }) => data.keep_writeback && group?.keep_writeback === false);
  const warningKey = JSON.stringify(atRisk.map(({ number, data, group }) => [number, data.name, group.id]));

  const readFile = async (event) => {
    const selected = event.target.files[0];
    event.target.value = "";
    setAcknowledged("");
    setError("");
    setFile(null);
    if (!selected) return;
    setBusy(true);
    try {
      if (selected.size > CLIENT_CSV_MAX_BYTES) throw new Error("CSV exceeds 1 MiB.");
      setFile({ name: selected.name, text: await selected.text() });
    } catch (error) {
      setError(error.message);
    } finally {
      setBusy(false);
    }
  };

  const importClients = async () => {
    setBusy(true);
    try {
      const created = [];
      const completed = await runClientBatch(valid, 1, async ({ data, group }, index) => {
        const client = checkClientResponse(await addClient(buildClientRequest(data, false)));
        if (group) created.push({ client, group, index });
      });
      // Reserve all requested addresses before group policy can move a client into its range.
      const assigned = await runClientBatch(created, 1, async ({ client, group }) => {
        if (!client?.id) throw new Error("The server did not return a client ID.");
        return checkClientResponse(await setClientGroup(client.id, group.id, false))?.note;
      });
      created.forEach(({ index }, position) => {
        const result = assigned[position];
        completed[index] = result.status === "Failed"
          ? { ...result, message: `Client created, but group assignment failed: ${result.message}` }
          : result;
      });
      let index = 0;
      const results = preview.map(({ errors }) => errors.length
        ? { status: "Skipped", message: errors.join(", ") }
        : completed[index++]);
      setReport({ preview, results });
      await refresh();
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal isOpen onClose={close} title={report ? "CSV import results" : "Import clients from CSV"} size="2xl" showCloseButton={!busy}>
      {report ? (
        <ClientBatchResults label="CSV import results" items={report.preview.map(({ number, row }) => ({
          key: number, name: `Row ${number} · ${row.name || "Unnamed client"}`,
        }))} results={report.results} />
      ) : (
        <>
          <p className="text-sm">Choose a CSV of up to 1 MiB and 1,000 data rows. Use the export column names. Group membership can change the client’s IP, writeback policy and game disks. Group policies apply after all valid rows are created. Imported clients keep their CSV image.</p>
          <Input type="file" accept=".csv,text/csv" aria-label="Clients CSV file" disabled={busy} onChange={readFile} />
          {(error || previewError) && <p role="alert" className="text-sm text-destructive">{error || previewError}</p>}
          {file && !previewError && (
            <>
              <p className="break-words text-sm">{file.name} · {valid.length} ready · {preview.length - valid.length} invalid</p>
              {!!preview.length && (
                <div className="max-h-[40vh] overflow-auto rounded-md border">
                  <table className="w-full text-left text-sm">
                    <thead><tr>{["Row", "Name", "MAC", "IP", "Group", "Image", "Snapshot", "Persistence", "Enabled", "Validation"].map((heading) =>
                      <th key={heading} scope="col" className="p-2">{heading}</th>)}</tr></thead>
                    <tbody>{preview.map(({ number, row, errors }) => (
                      <tr key={number} className="border-t align-top">
                        {[number, ...CLIENT_CSV_FIELDS.map((field) => row[field]), errors.join(", ") || "Ready"].map((value, index) =>
                          <td key={index} className="p-2 break-all">{value}</td>)}
                      </tr>
                    ))}</tbody>
                  </table>
                </div>
              )}
            </>
          )}
          {atRisk.length > 0 && (
            <div className="space-y-2 rounded-md border border-destructive p-3 text-sm text-destructive">
              <p>These rows request persistence, but their group disables it. Any disk changes will be lost when their disks reset or are replaced.</p>
              <ul className="list-disc pl-5">{atRisk.map(({ number, data }) => <li key={number}>Row {number} · {data.name}</li>)}</ul>
              <label className="flex items-center gap-2">
                <Checkbox checked={acknowledged === warningKey} disabled={busy}
                  onCheckedChange={(checked) => setAcknowledged(checked ? warningKey : "")} />
                I understand that group policy disables persistence for these rows
              </label>
            </div>
          )}
          {busy && <p role="status">Processing CSV…</p>}
        </>
      )}
      <div className="flex justify-end gap-2">
        <Button variant="outline" disabled={busy} onClick={close}>{report ? "Close" : "Cancel"}</Button>
        {!report && <Button disabled={busy || !valid.length || (!!atRisk.length && acknowledged !== warningKey)} onClick={importClients}>Import {valid.length} clients</Button>}
      </div>
    </Modal>
  );
}
