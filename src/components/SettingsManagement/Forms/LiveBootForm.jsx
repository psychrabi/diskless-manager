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
  const { fields, append, remove } = useFieldArray({ control, name: "entries" });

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
            Requires at least one entry. The menu times out into an iPXE shell.
          </FieldDescription>
        </FieldContent>
      </Field>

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
            onClick={() => append({ label: "", kernel: "", initrd: "", cmdline: "" })}
          >
            Add live boot entry
          </Button>
        </div>
      </div>
    </div>
  );
}

export default LiveBootForm;
