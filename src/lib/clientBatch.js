export async function runClientBatch(items, concurrency, execute) {
  const results = new Array(items.length);
  let next = 0;
  await Promise.all(Array.from({ length: Math.min(concurrency, items.length) }, async () => {
    while (next < items.length) {
      const index = next++;
      try {
        results[index] = { status: "Succeeded", message: await execute(items[index], index) };
      } catch (error) {
        results[index] = { status: "Failed", message: error.message || String(error) };
      }
    }
  }));
  return results;
}

export function checkClientResponse(response) {
  if (response?.success === false) {
    throw new Error(response.message || response.error || "Request failed");
  }
  return response;
}
