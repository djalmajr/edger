/** Runs a request that ends at the limit, its body included, or before it when the caller gives up. */
export async function withDeadline<T>(
  run: (signal: AbortSignal) => Promise<T>,
  { limitMs, reason, signal: caller }: {
    limitMs: number;
    /** What the request fails with at the limit. */
    reason: Error;
    signal?: AbortSignal;
  },
): Promise<T> {
  const controller = new AbortController();
  const giveUp = () => controller.abort(caller?.reason);
  if (caller?.aborted) giveUp();
  caller?.addEventListener("abort", giveUp);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<never>((_resolve, reject) => {
    timer = setTimeout(() => {
      // First the reason, then the abort: what the request does later is ignored.
      reject(reason);
      controller.abort();
    }, limitMs);
  });
  try {
    return await Promise.race([run(controller.signal), deadline]);
  } finally {
    clearTimeout(timer);
    caller?.removeEventListener("abort", giveUp);
  }
}
