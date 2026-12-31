import { apiRequest } from "../client";

/** Network cards kept from adapted Windows images. */
export const listNetworkCards = () => apiRequest("/api/network-cards");
export const saveNetworkCards = (imageId, snapshot) => apiRequest("/api/network-cards", {
  method: "POST",
  body: JSON.stringify({ image_id: imageId, snapshot }),
});
export const removeNetworkCard = (id) => apiRequest(`/api/network-cards/${encodeURIComponent(id)}`, { method: "DELETE" });
