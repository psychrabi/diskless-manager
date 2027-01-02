import { useState } from "react";
import { Modal } from "@/components/ui";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { addClient } from "@/api/modules/clients";
import { setClientGroup } from "@/api/modules/groups";
import { CLIENT_CSV_FIELDS, CLIENT_CSV_MAX_BYTES, previewClientCsv } from "@/lib/clientCsv";
import { checkClientResponse, groupJoinResult, runClientBatch } from "@/lib/clientBatch";
import { buildClientRequest } from "./ClientForm/clientRequest";
import ClientBatchResults from "./ClientBatchResults";

const groupResult = (result) => result.status === "Failed"
  ? { ...result, message: `Client created, but group assignment failed: ${result.message}` }
  : result;

const resultText = ({ status, message }) => (message ? `${status} · ${message}` : status);

export default function ClientCsvImport({ clients, groups, images, imageRecords, targetPrefix, onClose, refresh }) {
  const [file, setFile] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [report, setReport] = useState(null);
  // The checked rows and their results so far. Created rows reach `clients` during
  // the import, so checking again would call them already registered.
  const [running, setRunning] = useState(null);
  const close = () => { if (!busy) onClose(); };
  let preview = running?.preview ?? [];
  let previewError;
  if (file && !report && !running) {
    try {
      preview = previewClientCsv(file.text, clients, groups, images, imageRecords, targetPrefix);
    } catch (error) {
      previewError = error.message;
    }
  }
  const valid = preview.filter(({ errors }) => !errors.length);
  const atRisk = valid.filter(({ data, group }) => data.keep_writeback && group?.keep_writeback === false);

  const readFile = async (event) => {
    const selected = event.target.files[0];
    event.target.value = "";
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
    const show = (row, result) => setRunning((current) => ({
      ...current, results: new Map(current.results).set(row, result),
    }));
    setRunning({ preview, results: new Map() });
    try {
      const created = [];
      const completed = await runClientBatch(valid, 1, async ({ data, group }, index) => {
        const client = checkClientResponse(await addClient(buildClientRequest(data, false)));
        if (group) created.push({ client, group, index });
        return group && { status: "Created", message: "joining its group" };
      }, (index, result) => show(valid[index].number, result));
      // Reserve all requested addresses before group policy can move a client into its range.
      const assigned = await runClientBatch(created, 1, async ({ client, group }) => {
        if (!client?.id) throw new Error("The server did not return a client ID.");
        return groupJoinResult(await setClientGroup(client.id, group.id, false));
      }, (position, result) => show(valid[created[position].index].number, groupResult(result)));
      created.forEach(({ index }, position) => {
        completed[index] = groupResult(assigned[position]);
      });
      let index = 0;
      const results = preview.map(({ errors }) => errors.length
        ? { status: "Skipped", message: errors.join(", ") }
        : completed[index++]);
      setReport({ preview, results });
      await refresh();
    } finally {
      setRunning(null);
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
                    <thead><tr>{["Row", "Name", "MAC", "IP", "Group", "Image", "Snapshot", "Persistence", "Enabled", running ? "Result" : "Validation"].map((heading) =>
                      <th key={heading} scope="col" className="p-2 whitespace-nowrap">{heading}</th>)}</tr></thead>
                    <tbody>{preview.map(({ number, row, errors }) => (
                      <tr key={number} className="border-t align-top">
                        {[number, ...CLIENT_CSV_FIELDS.map((field) => row[field])].map((value, index) =>
                          <td key={index} className="p-2 whitespace-nowrap">{value}</td>)}
                        <td className="min-w-64 p-2 break-words">
                          {errors.join(", ") || (running ? resultText(running.results.get(number) ?? { status: "Waiting" }) : "Ready")}
                        </td>
                      </tr>
                    ))}</tbody>
                  </table>
                </div>
              )}
            </>
          )}
          {atRisk.length > 0 && (
            <div className="space-y-2 rounded-md border p-3 text-sm">
              <p>These rows ask to keep disk changes, but their group does not. Once they join it, their disk changes are no longer kept.</p>
              <ul className="list-disc pl-5">{atRisk.map(({ number, data }) => <li key={number}>Row {number} · {data.name}</li>)}</ul>
            </div>
          )}
          {busy && <p role="status">Processing CSV…</p>}
        </>
      )}
      <div className="flex justify-end gap-2">
        <Button variant="outline" disabled={busy} onClick={close}>{report ? "Close" : "Cancel"}</Button>
        {!report && <Button disabled={busy || !valid.length} onClick={importClients}>Import {valid.length} {valid.length === 1 ? "client" : "clients"}</Button>}
      </div>
    </Modal>
  );
}
