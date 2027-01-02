import { Checkbox } from "@/components/ui/checkbox";
import { TableHead, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";

const headerCellClass = (baseClassName = "", fixed) => {
  return cn(
    "h-10 px-3 text-xs font-semibold text-muted-foreground",
    baseClassName,
    fixed && "bg-muted"
  );
};

const ClientTableHeader = ({ fixed = false, selectAll }) => {
  return (
    <TableRow
      className={cn(
        "hidden border-border bg-muted/60 hover:bg-muted/60 xl:table-row",
        fixed && "z-10 bg-muted"
      )}
    >
      {selectAll && <TableHead className={headerCellClass("w-10", fixed)}><Checkbox {...selectAll} /></TableHead>}
      <TableHead className={headerCellClass("min-w-48", fixed)}>Name</TableHead>
      <TableHead className={headerCellClass("hidden xl:table-cell", fixed)}>
        Network
      </TableHead>
      <TableHead className={headerCellClass("text-center", fixed)}>
        I/O (MB/s)
        <span className="block text-xs font-normal text-muted-foreground">Read / write</span>
      </TableHead>
      <TableHead className={headerCellClass("hidden text-center lg:table-cell max-2xl:hidden", fixed)}>
        I/O (Total)
        <span className="block text-xs font-normal text-muted-foreground">Read / written</span>
      </TableHead>
      <TableHead className={headerCellClass("hidden text-center xl:table-cell", fixed)}>
        Image
      </TableHead>
      <TableHead className={headerCellClass("text-center", fixed)}>Mode</TableHead>
      <TableHead className={headerCellClass("hidden text-center lg:table-cell max-2xl:hidden", fixed)}>
        Uptime
      </TableHead>
      <TableHead className={headerCellClass("sticky right-0 z-20 w-32 bg-muted text-center", fixed)}>
        Actions
      </TableHead>
    </TableRow>
  );
};

export default ClientTableHeader;
