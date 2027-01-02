export const emptyWindowsProfile = {
  enabled: false, username: "", password: "", locale: "en-US", inputLocale: "en-US", timezone: "", autologon: false, administrator: false,
};

export const windowsProfileComplete = (profile) =>
  !profile.enabled || Boolean(profile.username.trim() && profile.password && profile.locale.trim() && profile.inputLocale.trim() && profile.timezone.trim());

export const windowsProfilePayload = (profile) => profile.enabled ? {
  windows_profile: {
    username: profile.username.trim(),
    password: profile.password,
    locale: profile.locale.trim(),
    input_locale: profile.inputLocale.trim(),
    timezone: profile.timezone.trim(),
    autologon: profile.autologon,
    administrator: profile.administrator,
  },
} : {};
