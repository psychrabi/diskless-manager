import { useSettings } from "@/hooks/useSettings";
import { useAppStore } from "@/store/useAppStore";
import { useToastStore } from "@/store/useToastStore";
import { zodResolver } from "@hookform/resolvers/zod";
import { useEffect } from "react";
import { useForm } from "react-hook-form";
import { Button, Card } from "@/components/ui";
import { getServiceIcon } from "@/constants/serviceIcons";

const UPDATE_MAP = {
  client_lifecycle: "updateClientLifecycle",
  client_features: "updateClientFeatures",
  live_boot: "updateLiveBoot",
  storage: "updateStoragePrewarm",
  windows_servicing: "updateWindowsServicing",
  dhcp: "updateDhcp",
  tftp: "updateTftp",
  http: "updateHttp",
  samba: "updateSamba",
  iscsi: "updateIscsi",
};

const DEFAULT_VALUES = {
  client_lifecycle: { non_persistent_reset_delay_minutes: 5, boot_handoff_seconds: 300 },
  client_features: {
    enable_chap_authentication: false,
    enable_experimental_nvme_target: false,
  },
  live_boot: {
    enabled: false,
    entries: [],
  },
  storage: {
    spare_prewarm: {
      enabled: false,
      max_ready_spares: 2,
      ttl_hours: 24,
      min_free_bytes: 50 * 1024 ** 3,
    },
    retention: {
      enabled: false,
      dry_run: true,
      min_keep_snapshots: 3,
      min_age_hours: 168,
    },
    maintenance: {
      enabled: false,
      scrub_interval_days: 30,
      trim_interval_days: 7,
      window_start_hour: 2,
      window_end_hour: 5,
    },
  },
  windows_servicing: {
    worker_host: "",
    worker_username: "",
    helper_executable_path: String.raw`C:\Program Files\Diskless Manager\diskless-windows-servicer.exe`,
    iscsi_portal: "",
    report_server_url: "",
    driver_install_strategy: "offline_dism",
  },
};

const ConfigForm = ({ schema, section, title, FormComponent }) => {
  const { info } = useToastStore();
  const settings = useSettings();
  const config = useAppStore((state) => state.appConfig);
  const updateFn = settings[UPDATE_MAP[section]];

  const {
    register,
    setValue,
    control,
    handleSubmit,
    formState: { errors, isSubmitting },
    reset,
  } = useForm({
    resolver: zodResolver(schema),
    defaultValues: config?.settings?.[section] || DEFAULT_VALUES[section] || {},
  });

  useEffect(() => {
    if (config?.settings?.[section]) {
      reset(config.settings[section]);
    } else {
      reset(DEFAULT_VALUES[section] || {});
    }
  }, [config, section, reset]);

  const onSubmit = async (data) => {
    info(`Updating ${title} Configurations`);
    await updateFn(data);
  };

  const sectionKey = {
    client_lifecycle: "Client Reset",
    client_features: "Client Features",
    live_boot: "Live Boot",
    storage: "Storage",
    windows_servicing: "Windows Servicing",
  }[section] || section.charAt(0).toUpperCase() + section.slice(1);

  return (
    <Card
      title={`${title} Configuration`}
      icon={getServiceIcon(section)}
      className="h-full"
      bodyClass="flex flex-1 flex-col"
    >
      <form onSubmit={handleSubmit(onSubmit)} className="flex h-full flex-col">
        <FormComponent
          setValue={setValue} control={control}
          register={register}
          errors={errors}
          config={config?.settings?.[section]}
        />
        <div className="mt-auto flex justify-end pt-4">
          <Button
            variant="primary"
            type="submit"
            loading={isSubmitting}
          >
            {isSubmitting ? "Saving\u2026" : `Save ${sectionKey} Settings`}
          </Button>
        </div>
      </form>
    </Card>
  );
};

export default ConfigForm;
