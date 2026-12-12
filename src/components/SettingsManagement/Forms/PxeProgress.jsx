export default function PxeProgress({ pending, failure }) {
  if (failure) return <p role="alert" className="col-span-full text-sm text-destructive">{failure}</p>;
  if (!pending) return null;
  return (
    <div className="col-span-full grid gap-2 text-sm" role="status">
      {pending}
      <progress className="h-2 w-full accent-primary" aria-label={pending} />
    </div>
  );
}
