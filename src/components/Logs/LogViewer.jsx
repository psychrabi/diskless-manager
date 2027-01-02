import { useLayoutEffect, useRef } from "react";
import { cn } from "@/lib/utils";

const LogViewer = ({ content, emptyText = "No log entries yet.", className = "" }) => {
  const viewport = useRef(null);
  const position = useRef({ top: 0, atBottom: true, anchor: null });
  const appliedTop = useRef(null);
  const occurrences = new Map();
  const rows = content ? content.replace(/\n$/, "").split("\n") : [emptyText];
  const keyedRows = rows.reverse().map((line) => {
    const occurrence = (occurrences.get(line) ?? 0) + 1;
    occurrences.set(line, occurrence);
    return { line, key: JSON.stringify([line, occurrence]) };
  }).reverse();

  useLayoutEffect(() => {
    const node = viewport.current;
    const { atBottom, anchor, top } = position.current;
    const row = anchor && Array.from(node.children).find((row) => row.dataset.line === anchor.key);
    const next = atBottom ? node.scrollHeight : row ? row.offsetTop + anchor.offset : top;
    const bounded = Math.max(0, Math.min(next, node.scrollHeight - node.clientHeight));
    node.scrollTop = bounded;
    appliedTop.current = node.scrollTop;
  }, [content, emptyText]);

  return (
    <pre
      ref={viewport}
      tabIndex={0}
      aria-label="Log output"
      onScroll={(event) => {
        const { scrollTop, scrollHeight, clientHeight, children } = event.currentTarget;
        // A filter can clamp the viewport and emit a scroll event without user input.
        if (scrollTop === appliedTop.current) return;
        appliedTop.current = null;
        const row = Array.from(children).find((row) => row.offsetTop + row.offsetHeight > scrollTop);
        position.current = {
          top: scrollTop,
          atBottom: scrollHeight - clientHeight - scrollTop <= 8,
          anchor: row ? { key: row.dataset.line, offset: scrollTop - row.offsetTop } : null,
        };
      }}
      className={cn(
        "relative [overflow-anchor:none] max-h-[calc(100vh-19rem)] overflow-auto whitespace-pre-wrap break-words rounded-xl border border-white/8 bg-[#06110f] p-4 font-mono-data text-sm leading-6 sm:text-xs text-[#b8d8d0] shadow-inner selection:bg-primary/30 selection:text-white",
        className
      )}
    >
      {keyedRows.map(({ line, key }) => (
        <span className="block min-h-[1lh]" key={key} data-line={key}>{line}</span>
      ))}
    </pre>
  );
};

export default LogViewer;
