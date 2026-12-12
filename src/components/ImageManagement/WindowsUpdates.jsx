import { Button } from "@/components/ui";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export default function WindowsUpdates({ value, onChange, supported, problem }) {
  const packages = value?.packages ?? [];
  const change = (patch) => onChange({ ...value, ...patch });
  const field = (index, key, text) => change({
    packages: packages.map((item, i) => i === index ? { ...item, [key]: text } : item),
  });
  const add = () => onChange({
    directory: value?.directory ?? "",
    packages: [...packages, { file: "", sha256: "" }],
  });
  return (
    <section className="grid gap-3 rounded-lg border p-3 md:col-span-2">
      <h4 className="font-medium">Windows updates</h4>
      <p className="text-sm text-muted-foreground">
        {supported
          ? "Use CAB or MSU files already on the worker. Enter prerequisites first. Every SHA-256 is checked before mounting the WIM."
          : "Check an updated Windows worker to enable offline updates."}
      </p>
      {value && (
        <>
          <Label htmlFor="update-folder">Update folder on worker</Label>
          <Input id="update-folder" placeholder="C:\Updates" value={value.directory}
            onChange={(event) => change({ directory: event.target.value })} />
          {packages.map((item, i) => (
            <fieldset key={i} className="grid gap-2 rounded-md border p-3">
              <legend className="px-1 text-sm">Package {i + 1}</legend>
              <Label htmlFor={`package-${i}`}>File name</Label>
              <Input id={`package-${i}`} value={item.file} placeholder="kb-example.msu"
                onChange={(event) => field(i, "file", event.target.value)} />
              <Label htmlFor={`digest-${i}`}>Expected SHA-256</Label>
              <Input id={`digest-${i}`} value={item.sha256} maxLength={64} className="font-mono"
                onChange={(event) => field(i, "sha256", event.target.value)} />
              <Button type="button" variant="ghost" onClick={() => packages.length === 1
                ? onChange(null) : change({ packages: packages.filter((_, index) => index !== i) })}>
                Remove package {i + 1}
              </Button>
            </fieldset>
          ))}
        </>
      )}
      {problem && <p role="alert" className="text-sm text-destructive">{problem}</p>}
      <Button type="button" variant="outline" disabled={!supported || packages.length >= 32} onClick={add}>
        Add update package
      </Button>
    </section>
  );
}
