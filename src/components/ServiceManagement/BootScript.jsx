import { Code, Eye } from "lucide-react";
import { Button, Card } from "@/components/ui";

function BootScript({ onViewConfig }) {
  return (
    <Card
      title={<h2>Boot Script</h2>}
      subtitle="Boot menu for PXE clients"
      icon={Code}
      className="pt-0"
    >
      <Button
        icon={Eye}
        variant="outline"
        onClick={() => onViewConfig("tftp-autoexec", "Boot Script")}
        title="View Config for Boot Script"
      >
        View Config
      </Button>
    </Card>
  );
}

export default BootScript;
