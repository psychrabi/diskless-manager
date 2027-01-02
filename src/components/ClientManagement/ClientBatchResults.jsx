export default function ClientBatchResults({ items, results, label }) {
  return (
    <ul aria-label={label} className="max-h-[45vh] space-y-2 overflow-auto rounded-md border p-3 text-sm">
      {items.map((item, index) => {
        const { status, message } = results[index];
        return (
          <li key={item.key} className="break-words">
            <strong>{item.name}</strong> · {status}{message && ` · ${message}`}
          </li>
        );
      })}
    </ul>
  );
}
