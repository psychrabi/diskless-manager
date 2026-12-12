import { usePxeAction } from "@/hooks/usePxeAction";
import PxeProgress from "./PxeProgress";
import { useState } from "react";
import catalog from "@/schema/liveCatalog.json";
import { Controller, useFieldArray } from "react-hook-form";
import { Button, Input } from "../../ui";
import { Checkbox } from "@/components/ui/checkbox";
import { Field, FieldContent, FieldDescription, FieldLabel } from "@/components/ui/field";

/**
 * Live boot menu for unregistered machines.
 *
 * Entries boot Linux kernels straight from their URLs, so this menu is safe
 * before a machine is enrolled and never attaches anything over iSCSI.
 */
function LiveBootForm({ control, register, errors }) {
  const [preset, setPreset] = useState(catalog[0].id);
  const [mirror, setMirror] = useState("");
  const { fields, append, remove } = useFieldArray({ control, name: "entries" });

  const task = usePxeAction();
  const addPreset = (url) => {
    const item = catalog.find((entry) => entry.id === preset);
    const base = url.trim().replace(/\/+$/, "");
    append({
      label: item.label, architecture: item.architecture, shim: "", cmdline: item.cmdline,
      kernel: base ? `${base}/${preset}/kernel` : item.kernel,
      initrd: base ? `${base}/${preset}/initrd` : item.initrd,
    });
  };

  const cache = async () => {
    const result = await task.run({ action: "cache", id: preset },
      "Downloading the kernel and initramfs to the server…", "Boot files cached. Save Live Boot settings to publish the entry.");
    if (result) addPreset(result.base);
  };

  return (
    <div className="flex flex-col gap-4">
      <p className="text-sm text-muted-foreground">
        Unregistered machines see this menu instead of the closed-enrollment
        screen. It is only offered while the enrollment window is closed;
        disabled clients stay denied.
      </p>
      <Field orientation="horizontal">
        <Controller
          name="enabled"
          control={control}
          defaultValue={false}
          render={({ field }) => (
            <Checkbox
              id="live-boot-enabled"
              name={field.name}
              ref={field.ref}
              checked={Boolean(field.value)}
              onCheckedChange={field.onChange}
              onBlur={field.onBlur}
            />
          )}
        />
        <FieldContent>
          <FieldLabel htmlFor="live-boot-enabled" className="cursor-pointer">
            Offer live boot to unregistered clients
          </FieldLabel>
          <FieldDescription>
            The first compatible image boots after 15 seconds. Choose a specific architecture for each distribution shim.
          </FieldDescription>
        </FieldContent>
      </Field>

      <div className="grid gap-3 rounded-lg border p-3 md:grid-cols-2">
        <label className="grid gap-1 text-sm">
          Distribution
          <select className="rounded-md border bg-background p-2" disabled={Boolean(task.pending)} value={preset} onChange={(event) => setPreset(event.target.value)}>
            {catalog.map((item) => <option key={item.id} value={item.id}>{item.label} ({item.architecture})</option>)}
          </select>
        </label>
        <label className="grid gap-1 text-sm">
          Local cache URL (optional)
          <input className="rounded-md border bg-background p-2" placeholder="http://server/live-cache" value={mirror} onChange={(event) => setMirror(event.target.value)} />
        </label>
        <p className="text-sm text-muted-foreground md:col-span-2">
          Installers can modify local disks. The first compatible entry starts automatically.
          Add directly from a mirror or cache the kernel and initramfs on this server. The installer or live filesystem may still need internet access.
        </p>
        <Button type="button" variant="outline" disabled={fields.length >= 32 || Boolean(task.pending)} onClick={() => addPreset(mirror)}>
          Add distribution
        </Button>
        <Button type="button" variant="outline" disabled={fields.length >= 32 || Boolean(task.pending)} onClick={cache}>
          Cache and add distribution
        </Button>
        <PxeProgress {...task} />
      </div>
      <div className="flex flex-col gap-3">
        {fields.map((field, index) => (
          <fieldset key={field.id} className="rounded-lg border border-border p-3">
            <legend className="px-1 text-sm font-medium">Entry {index + 1}</legend>
            <div className="grid gap-3 md:grid-cols-2">
              <Input
                label="Label"
                register={register(`entries.${index}.label`)}
                error={errors.entries?.[index]?.label?.message}
                placeholder="Ubuntu Live"
              />
              <label className="grid gap-1 text-sm">
                Architecture
                <select
                  className="rounded-md border bg-background px-3 py-2"
                  {...register(`entries.${index}.architecture`)}
                >
                  <option value="any">Any architecture</option>
                  <option value="x86_64">x86_64</option>
                  <option value="arm64">ARM64</option>
                </select>
              </label>
              <Input
                label="Distribution shim URL (optional, UEFI)"
                register={register(`entries.${index}.shim`)}
                error={errors.entries?.[index]?.shim?.message}
                placeholder="https://mirror.example/EFI/BOOT/BOOTX64.EFI"
              />
              <Input
                label="Kernel URL"
                register={register(`entries.${index}.kernel`)}
                error={errors.entries?.[index]?.kernel?.message}
                placeholder="http://mirror.example/ubuntu/vmlinuz"
              />
              <Input
                label="Initrd URL (optional)"
                register={register(`entries.${index}.initrd`)}
                error={errors.entries?.[index]?.initrd?.message}
                placeholder="http://mirror.example/ubuntu/initrd.img"
              />
              <Input
                label="Kernel command line"
                register={register(`entries.${index}.cmdline`)}
                error={errors.entries?.[index]?.cmdline?.message}
                placeholder="ip=dhcp"
              />
            </div>
            <div className="mt-3 flex justify-end">
              <Button type="button" variant="ghost" size="sm" onClick={() => remove(index)}>
                Remove entry
              </Button>
            </div>
          </fieldset>
        ))}
        <div>
          <Button
            type="button"
            variant="outline"
            onClick={() => append({ architecture: "any", shim: "", label: "", kernel: "", initrd: "", cmdline: "" })}
          >
            Add live boot entry
          </Button>
        </div>
      </div>
    </div>
  );
}

export default LiveBootForm;
