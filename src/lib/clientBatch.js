// `execute` resolves to a message, or to a whole result when it did not simply succeed.
// `onResult` sees each result as soon as its item finishes.
export async function runClientBatch(items, concurrency, execute, onResult) {
  const results = new Array(items.length);
  let next = 0;
  await Promise.all(Array.from({ length: Math.min(concurrency, items.length) }, async () => {
    while (next < items.length) {
      const index = next++;
      try {
        const outcome = await execute(items[index], index);
        results[index] = outcome?.status ? outcome : { status: "Succeeded", message: outcome };
      } catch (error) {
        results[index] = { status: "Failed", message: error.message || String(error) };
      }
      onResult?.(index, results[index]);
    }
  }));
  return results;
}

/** Result of `setClientGroup`: a client can join without taking every setting. */
export function groupJoinResult(response) {
  const joined = checkClientResponse(response);
  return { status: joined?.needs_attention ? "Needs attention" : "Succeeded", message: joined?.note };
}

export function checkClientResponse(response) {
  if (response?.success === false) {
    throw new Error(response.message || response.error || "Request failed");
  }
  return response;
}
