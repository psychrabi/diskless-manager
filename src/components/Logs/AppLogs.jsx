import { clearLogs, getLogDates } from "@/api/modules/logs";
import { Button, Card, Select } from "@/components/ui";
import { NativeSelectOption } from "@/components/ui/native-select";
import { useAuth } from "@/contexts/auth";
import { useConfirm } from "@/contexts/confirmDialog";
import { useLogs } from "@/hooks/useLogs";
import { useToastStore } from "@/store/useToastStore";
import { BrushCleaning, RefreshCw } from "lucide-react";
import { useEffect, useState } from "react";
import LogViewer from "./LogViewer";

const levels = ["ERROR", "WARN", "NOTICE", "INFO", "DEBUG", "TRACE", "UNKNOWN"];
const entryHeader = /^\d{4}-\d{2}-\d{2}T\S+\s+(ERROR|WARN|NOTICE|INFO|DEBUG|TRACE|UNKNOWN)\s/;

function filterLogs(text, search, level) {
  if (!search && !level) return text;
  const entries = [];
  for (const line of text.split("\n")) {
    const header = entryHeader.exec(line);
    if (header || !entries.length) entries.push({ level: header?.[1] ?? "UNKNOWN", lines: [] });
    entries.at(-1).lines.push(line);
  }
  return entries
    .filter((entry) => !level || entry.level === level)
    .map((entry) => entry.lines.join("\n"))
    .filter((entry) => entry.toLowerCase().includes(search))
    .join("\n");
}

export default function AppLogs({ unit = null }) {
  const confirm = useConfirm();
  const { user } = useAuth();
  const { success, error } = useToastStore();
  const [search, setSearch] = useState("");
  const [level, setLevel] = useState("");
  const [lines, setLines] = useState(50);
  const [date, setDate] = useState("");
  const [journalDate, setJournalDate] = useState("");
  const [today, setToday] = useState("");
  const requestedDate = unit ? journalDate : date;
  const selectedDate = requestedDate === today ? "" : requestedDate;
  const [dates, setDates] = useState([]);
  const [datesUnavailable, setDatesUnavailable] = useState(false);
  const [follow, setFollow] = useState(false);
  const [clearing, setClearing] = useState(false);
  const { result, refresh } = useLogs(unit, lines, selectedDate, follow && !selectedDate);
  const logs = result?.text ?? "";
  const filtered = filterLogs(logs, search.trim().toLowerCase(), level);

  useEffect(() => {
    if (unit) return;
    let current = true;
    getLogDates().then(({ dates, today }) => {
      if (current) {
        setToday(today ?? "");
        setDates(dates.filter((date) => date !== today).reverse());
        setDatesUnavailable(false);
      }
    }).catch(() => {
      if (current) setDatesUnavailable(true);
    });
    return () => { current = false; };
  }, [unit]);

  async function handleClearLogs() {
    if (!await confirm({ title: "Clear application logs?", description: "This permanently removes the captured application logs. Save any diagnostics you need before clearing them.", confirmText: "Clear logs", confirmVariant: "destructive" })) return;
    setClearing(true);
    try {
      await clearLogs();
      success("Logs", "Application logs have been cleared successfully.");
      refresh();
    } catch (e) {
      error(`Failed to clear logs ${e?.message ?? String(e)}`);
    } finally {
      setClearing(false);
    }
  }

  return (
    <Card
      title={unit ? `${unit} logs` : "Application logs"}
      className="overflow-hidden"
      bodyClass="p-3 pt-1"
      actions={
        <>
          <Button onClick={refresh} variant="info" size="sm" icon={RefreshCw} title="Refresh logs">
            Refresh
          </Button>
          {!unit && user?.role === "admin" && (
            <Button onClick={handleClearLogs} variant="destructive" size="sm" icon={BrushCleaning}
              disabled={clearing || !logs || Boolean(selectedDate)} title="Clear logs">
              Clear logs
            </Button>
          )}
        </>
      }
    >
      <div className="mb-3 flex flex-wrap items-end gap-3 text-sm">
        <label className="grid gap-1">
          Filter text
          <input type="search" className="h-9 rounded-md border bg-background px-2" value={search}
            onChange={(event) => setSearch(event.target.value)} />
        </label>
        <label className="grid gap-1">
          Level
          <Select value={level} onChange={(event) => setLevel(event.target.value)}>
            <NativeSelectOption value="">All levels</NativeSelectOption>
            {levels.map((value) => <NativeSelectOption key={value}>{value}</NativeSelectOption>)}
          </Select>
        </label>
        <label className="grid gap-1">
          Lines
          <Select value={lines} onChange={(event) => setLines(Number(event.target.value))}>
            {[50, 100, 250, 500, 1000].map((value) => <NativeSelectOption key={value}>{value}</NativeSelectOption>)}
          </Select>
        </label>
        {unit ? (
          <label className="grid gap-1">
            Day (UTC)
            <input type="date" className="h-9 rounded-md border bg-background px-2" value={journalDate}
              onChange={(event) => setJournalDate(event.target.value)} />
          </label>
        ) : (
          <label className="grid gap-1">
            Day
            <Select value={selectedDate} onChange={(event) => setDate(event.target.value)}>
              <NativeSelectOption value="">Today</NativeSelectOption>
              {dates.map((value) => <NativeSelectOption key={value}>{value}</NativeSelectOption>)}
            </Select>
            {datesUnavailable && <span role="status">Archived dates unavailable</span>}
          </label>
        )}
        <label className="flex h-9 items-center gap-2">
          <input type="checkbox" checked={follow && !selectedDate} disabled={Boolean(selectedDate)}
            onChange={(event) => setFollow(event.target.checked)} />
          Live follow
        </label>
      </div>
      {result?.error && <p role="status" className="mb-2 text-sm">Logs unavailable. {result.error}</p>}
      <LogViewer key={JSON.stringify([unit, selectedDate])} content={filtered}
        emptyText={!result ? "Loading logs…" : logs ? "No matching log entries." : undefined} />
    </Card>
  );
}
