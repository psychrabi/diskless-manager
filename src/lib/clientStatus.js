/** "Booted" is an online client whose Diskless Client is checking in. */
export const isOnlineStatus = (status) =>
  typeof status === "string" && ["online", "booted"].includes(status.toLowerCase());
