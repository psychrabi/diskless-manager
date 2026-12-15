import { Badge } from "@/components/ui/badge";
import { Check, Package, RefreshCw } from "lucide-react";
import {
  Button,
  Card,
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui";

const DependencyStep = ({
  dependencies,
  checking,
  onRefresh,
  onInstall,
  installing,
}) => {
  return (
    <Card
      title="System Dependencies"
      subtitle="The following packages are required for the system to function
          correctly."
      icon={Package}
      className="border-t-4 border-primary overflow-hidden"
      actions={
        <Button
          variant="ghost"
          size="icon"
          title="Refresh dependencies"
          aria-label="Refresh dependencies"
          onClick={onRefresh}
          disabled={checking}
        >
          <RefreshCw className={checking ? "animate-spin" : ""} size={16} />
        </Button>
      }
    >

      <div className="border rounded-xl overflow-hidden bg-muted/50 backdrop-blur-sm">
        <div className="space-y-2 p-3 md:hidden">
          {dependencies.map((svc) => (
            <article key={svc.name} data-testid="dependency-mobile-card" className="rounded-lg border bg-background p-3">
              <div className="flex items-start justify-between gap-3">
                <div className="min-w-0">
                  <h3 className="break-all font-medium">{svc.name}</h3>
                  <p className="mt-1 break-all text-xs text-muted-foreground">{svc.version || "---"}</p>
                </div>
                {svc.installed ? (
                  <Badge variant="outline" className="gap-1 border-success/30 text-success"><Check size={12} /> Installed</Badge>
                ) : <Badge variant="outline" className="gap-1 border-warning/30 text-warning">Missing</Badge>}
              </div>
              {!svc.installed && <Button className="mt-3 w-full" variant="success" size="sm" loading={installing === svc.name} onClick={() => onInstall(svc.name)}>Install</Button>}
            </article>
          ))}
        </div>
        <div className="hidden md:block">
        <Table>
          <TableHeader>
            <TableRow className="bg-muted/50">
              <TableHead>Package</TableHead>
              <TableHead>Version</TableHead>
              <TableHead className="text-center">Status</TableHead>
              <TableHead className="text-right">Action</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {dependencies.map((svc) => (
              <TableRow
                key={svc.name}
                className="hover:bg-muted/20 transition-colors"
              >
                <TableCell className="font-medium">{svc.name}</TableCell>
                <TableCell className=" text-xs">
                  {svc.version || "---"}
                </TableCell>
                <TableCell className="text-center">
                  {svc.installed ? (
                    <Badge variant="outline" className="gap-1 border-success/30 text-success">
                      <Check size={12} /> Installed
                    </Badge>
                  ) : (
                    <Badge variant="outline" className="gap-1 border-warning/30 text-warning">
                      Missing
                    </Badge>
                  )}
                </TableCell>
                <TableCell className="text-right">
                  {!svc.installed && (
                    <Button
                      variant="success"
                      size="xs"
                      loading={installing === svc.name}
                      onClick={() => onInstall(svc.name)}
                    >
                      Install
                    </Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
        </div>
      </div>

    </Card>
  );
};

export default DependencyStep;
