import { Input } from "@/components/ui";
import { Badge } from "@/components/ui/badge";

// Suggestions only: Windows accepts more time zone IDs than these.
const timeZones = [
  "UTC", "GMT Standard Time", "W. Europe Standard Time", "Central Europe Standard Time", "Romance Standard Time", "E. Europe Standard Time",
  "Turkey Standard Time", "Russian Standard Time", "Arab Standard Time", "Arabian Standard Time", "Pakistan Standard Time", "India Standard Time",
  "Nepal Standard Time", "Bangladesh Standard Time", "SE Asia Standard Time", "China Standard Time", "Singapore Standard Time", "Tokyo Standard Time",
  "Korea Standard Time", "AUS Eastern Standard Time", "New Zealand Standard Time", "South Africa Standard Time", "W. Central Africa Standard Time",
  "E. Africa Standard Time", "Egypt Standard Time", "E. South America Standard Time", "Argentina Standard Time", "Atlantic Standard Time",
  "Eastern Standard Time", "Central Standard Time", "Mountain Standard Time", "US Mountain Standard Time", "Pacific Standard Time",
  "Alaskan Standard Time", "Hawaiian Standard Time",
];

export default function WindowsProfileFields({ profile, onChange, disabled }) {
  const text = (field, label, props = {}) => (
    <div className="grid gap-1.5">
      <label htmlFor={`factory-windows-${field}`} className="text-xs font-medium text-muted-foreground">{label}</label>
      <Input id={`factory-windows-${field}`} value={profile[field]} onChange={(event) => onChange(field, event.target.value)} className="h-10" disabled={disabled} autoComplete="off" {...props} />
    </div>
  );
  const checkbox = (field, label) => (
    <label className="flex items-center gap-2 text-sm">
      <input type="checkbox" checked={profile[field]} onChange={(event) => onChange(field, event.target.checked)} disabled={disabled} />
      {label}
    </label>
  );
  return (
    <fieldset className="grid gap-3 rounded-xl border border-border/70 bg-muted/10 p-3">
      <legend className="sr-only">Windows first-run setup</legend>
      <div className="flex flex-wrap items-center gap-2">
        {checkbox("enabled", "Answer the Windows first-run questions")}
        <Badge variant="outline">Experimental</Badge>
      </div>
      <p className="text-xs text-muted-foreground">This has not been tested on a real Windows installation.</p>
      {!profile.enabled && <p className="text-xs text-muted-foreground">Otherwise Windows asks for the region, keyboard and account on each PC.</p>}
      {profile.enabled && <>
        <div className="grid gap-3 sm:grid-cols-2">
          {text("username", "Local account name", { maxLength: 20 })}
          {text("password", "Account password", { type: "password", autoComplete: "new-password", maxLength: 127 })}
          {text("locale", "Language and region", { placeholder: "en-US" })}
          {text("inputLocale", "Keyboard", { placeholder: "en-US or 0409:00000409" })}
          {text("timezone", "Windows time zone", { placeholder: "W. Europe Standard Time", list: "factory-windows-timezones" })}
          <datalist id="factory-windows-timezones">{timeZones.map((zone) => <option key={zone} value={zone} />)}</datalist>
        </div>
        <p className="text-xs text-muted-foreground">Every PC that uses this image shares one completed first boot: the same account, password and Windows installation, not a first boot of its own.</p>
        {checkbox("administrator", "Make this account an administrator")}
        {!profile.administrator && <p className="text-xs text-muted-foreground">Windows will have no administrator account you can sign in with.</p>}
        {checkbox("autologon", "Sign in automatically")}
        {profile.autologon && <p className="text-xs text-muted-foreground">The password then stays in the image in protected form. An administrator of any PC that boots it can recover it.</p>}
        <p className="text-xs text-muted-foreground">The password crosses the installer network unencrypted and is readable on the private draft until the first boot removes it. Use a password you use nowhere else. The language must be included in the ISO.</p>
        <p className="text-xs text-muted-foreground">The page file and free space are not checked, so the password might be recoverable from the image even without automatic sign-in.</p>
      </>}
    </fieldset>
  );
}
