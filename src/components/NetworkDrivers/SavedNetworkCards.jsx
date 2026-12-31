import { useEffect, useState } from "react";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Button } from "@/components/ui";
import { Card, CardDescription, CardTitle } from "@/components/ui/card";
import { NativeSelect, NativeSelectOption } from "@/components/ui/native-select";
import { useConfirm } from "@/contexts/confirmDialog";
import { useToastStore } from "@/store/useToastStore";
import { getStorageOrderedSnapshots, listMasters } from "@/api/modules/images";
import { listNetworkCards, removeNetworkCard, saveNetworkCards } from "@/api/modules/networkCards";

const TITLE = "Saved network cards";

export default function SavedNetworkCards() {
  const [cards, setCards] = useState(null);
  const [error, setError] = useState("");
  const [images, setImages] = useState([]);
  const [imageId, setImageId] = useState("");
  const [snapshots, setSnapshots] = useState([]);
  const [snapshot, setSnapshot] = useState("");
  const [busy, setBusy] = useState(false);
  const { success, error: toastError } = useToastStore();
  const confirm = useConfirm();

  useEffect(() => {
    listNetworkCards().then(setCards).catch((err) => setError(err.message || "Could not load the saved network cards."));
    listMasters()
      .then((items) => setImages(items.filter((item) => item.os_type === "windows" && item.status === "ready")))
      .catch((err) => toastError(TITLE, err.message || "Could not load the Windows images."));
  }, [toastError]);
  useEffect(() => {
    if (!imageId) return;
    let cancelled = false;
    getStorageOrderedSnapshots(imageId).then((items) => {
      if (cancelled) return;
      setSnapshots(items);
      setSnapshot(items.at(-1)?.name ?? "");
    }).catch((err) => { if (!cancelled) toastError(TITLE, err.message || "Could not load the snapshots."); });
    return () => { cancelled = true; };
  }, [imageId, toastError]);

  const run = async (action) => {
    setBusy(true);
    try {
      const message = await action();
      setCards(await listNetworkCards());
      setError("");
      success(TITLE, message);
    } catch (err) {
      toastError(TITLE, err.message || "The operation failed.");
    } finally { setBusy(false); }
  };
  const save = () => run(async () => {
    const { cards: names } = await saveNetworkCards(imageId, snapshot);
    return `Saved ${names.join(", ")}.`;
  });
  const remove = async (card) => {
    if (!await confirm({
      title: "Remove Saved Network Card",
      description: `Remove ${card.name}? Images that already have it keep it.`,
      confirmText: "Remove",
      cancelText: "Cancel",
      confirmVariant: "destructive",
    })) return;
    await run(async () => {
      await removeNetworkCard(card.id);
      return `${card.name} was removed.`;
    });
  };

  return (
    <Card className="p-6">
      <div>
        <CardTitle>{TITLE}</CardTitle>
        <CardDescription>
          Cards that Windows images are already prepared for. Image Factory saves them when it publishes an image adapted on a PC, and can add them to other Windows images without that PC.
        </CardDescription>
      </div>
      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      {cards?.length === 0 && <p className="text-sm text-muted-foreground">No cards are saved yet. Save them from an image that already boots your PCs.</p>}
      {cards?.length > 0 && (
        <Table aria-label={TITLE}>
          <TableHeader>
            <TableRow>
              <TableHead>Name</TableHead>
              <TableHead>Device</TableHead>
              <TableHead>Saved from</TableHead>
              <TableHead className="text-right">Actions</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {cards.map((card) => (
              <TableRow key={card.id}>
                <TableCell className="whitespace-normal font-semibold">{card.name}</TableCell>
                <TableCell className="min-w-48 whitespace-normal break-all font-mono-data text-xs text-muted-foreground">{card.instance_id}</TableCell>
                <TableCell className="whitespace-normal break-all text-xs text-muted-foreground">{card.source}</TableCell>
                <TableCell className="text-right">
                  <Button variant="outline" size="sm" disabled={busy} aria-label={`Remove ${card.name} (${card.instance_id})`} onClick={() => remove(card)}>Remove</Button>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
      <div className="grid gap-3 sm:grid-cols-2">
        <div className="grid gap-1.5">
          <label htmlFor="cards-image" className="text-xs font-medium text-muted-foreground">Windows image</label>
          <NativeSelect id="cards-image" value={imageId} disabled={busy} onChange={(event) => { setImageId(event.target.value); setSnapshots([]); setSnapshot(""); }}>
            <NativeSelectOption value="">Select an image</NativeSelectOption>
            {images.map((image) => <NativeSelectOption key={image.id} value={image.id}>{image.name}</NativeSelectOption>)}
          </NativeSelect>
        </div>
        <div className="grid gap-1.5">
          <label htmlFor="cards-snapshot" className="text-xs font-medium text-muted-foreground">Snapshot</label>
          <NativeSelect id="cards-snapshot" value={snapshot} disabled={busy || !snapshots.length} onChange={(event) => setSnapshot(event.target.value)}>
            <NativeSelectOption value="">Select a snapshot</NativeSelectOption>
            {snapshots.map(({ name }) => <NativeSelectOption key={name} value={name}>{name}</NativeSelectOption>)}
          </NativeSelect>
        </div>
      </div>
      <Button className="self-start" disabled={busy || !snapshot} onClick={save}>{busy ? "Working…" : "Save cards from image"}</Button>
    </Card>
  );
}
