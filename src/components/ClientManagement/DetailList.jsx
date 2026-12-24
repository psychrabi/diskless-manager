/** Rows without a value are left out: a computer often has no data for a field. */
export function DetailList({ rows }) {
  const known = rows.filter(([, value]) => value);
  if (known.length === 0) {
    return <p className="text-sm text-muted-foreground">Not reported by this computer.</p>;
  }
  return (
    <dl className="grid gap-1 text-sm">
      {known.map(([label, value], index) => (
        <div key={`${label}-${index}`} className="flex items-baseline justify-between gap-4">
          <dt className="shrink-0 text-muted-foreground">{label}</dt>
          <dd className="text-right break-words">{value}</dd>
        </div>
      ))}
    </dl>
  );
}
