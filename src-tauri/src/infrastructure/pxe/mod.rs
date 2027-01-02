pub mod assets;
pub mod driver_injection;
pub mod driver_manifest;
pub mod driver_selection;
pub mod ibft;
pub mod installation;
mod ipxe;
pub mod linux_client_tools;
pub mod live_boot;
pub(crate) mod microsoft_nic_catalog;
pub mod nic_inventory;
pub mod nvmeof;
pub mod proxy;
pub mod ultravnc;
mod windows_acl;
pub mod windows_boot_arming;
pub mod windows_client_tools;
pub mod windows_driver_injection;
pub mod windows_editions;
pub(crate) mod windows_first_boot;
pub mod windows_image_preparation;
pub mod windows_inf;
pub mod windows_iscsi_servicing;
pub mod windows_linux_registry;
pub mod windows_nexboot_adaptation;
pub mod windows_personalization;
pub mod windows_remote_servicing;
pub mod windows_saved_nic;
pub mod windows_super_candidate;

pub use driver_injection::{
    DriverInjectionStatus, NetworkDriverInjectionPlugin, NetworkDriverPackage,
};
pub use driver_manifest::{DriverManifest, DriverManifestEntry};
pub use driver_selection::{
    normalize_hardware_ids, pnp_id_matches, select_compatible_for_image, select_drivers,
    select_managed_image_driver_ids, ImageDriverTarget, NetworkDriverSelectorInput,
    SelectedNetworkDriver,
};
pub use ipxe::*;
pub use nic_inventory::{
    parse_inventory_payload, FirmwareInterface, NicInventoryPayload, ValidatedNicInventory,
};
pub use nvmeof::*;
pub use windows_boot_arming::{
    boot_arm_config_for_client, boot_arm_config_for_nics, boot_arm_policy_digest,
    build_plan as build_windows_boot_arm_plan, critical_device_for_boot_nic, hive_is_dirty,
    BootNicCriticalDevice, BootNicDriverFlags, BootNicIdentitySource, ExistingCriticalDevice,
    RegistryArmChange, RegistryArmValue, WindowsBootArmConfig, WindowsBootArmPlan,
    WindowsBootArmResult, WindowsBootArmer, WindowsBootInventory, NETWORK_ADAPTER_CLASS_GUID,
};
pub use windows_driver_injection::{
    WindowsDriverInjectionRequest, WindowsDriverInjectionResult, WindowsDriverInjector,
};
pub use windows_image_preparation::{
    servicing_available as windows_servicing_available, WindowsDriverInstallStrategy,
    WindowsImagePreparationRequest, WindowsImagePreparationResult, WindowsImagePreparer,
};
pub use windows_inf::{inspect_inf_file, parse_inf, WindowsInfMetadata};
pub use windows_personalization::{WindowsPersonalizationDiff, WindowsPersonalizationPlan};

pub use windows_remote_servicing::{
    RemoteWindowsCapabilitiesRequest, RemoteWindowsCatalogPreparationResult, RemoteWindowsServicer,
    RemoteWindowsServicingCapabilities, RemoteWindowsServicingRequest, StagedDriverPackage,
};

pub mod windows_volume_safety;
