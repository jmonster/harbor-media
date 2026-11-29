/**
 * Page-side entry: registers the service worker, takes part in the owner
 * election (a Web Lock held for the window's lifetime), and serves the
 * worker's probes and range requests when this window owns connections.
 */
import { OWNER_LOCK } from "./protocol";
import { Owner } from "./owner";

export type Started = { owner: () => Owner | undefined };

export async function startHarborMedia(urls: { worker: string; storage: string; wasm?: string }): Promise<Started> {
  let owner: Owner | undefined;
  const sw = navigator.serviceWorker;
  sw.addEventListener("message", (event) => {
    const port = event.ports[0];
    if (event.data?.type === "probe") port?.postMessage({ owner: !!owner });
    else if (event.data?.type === "range") {
      if (owner) owner.range(event.data.request, port);
      else port.postMessage({ type: "error", status: 503, message: "This window does not own connections" });
    }
  });
  sw.startMessages();
  await sw.register(urls.worker, { scope: "/" });
  await sw.ready;
  if (!sw.controller) await new Promise<void>((resolve) => sw.addEventListener("controllerchange", () => resolve(), { once: true }));
  const elected = new Promise<void>((resolve, reject) => {
    navigator.locks
      .request(OWNER_LOCK, async () => {
        owner = await Owner.create(urls);
        sw.controller?.postMessage({ type: "owner" });
        resolve();
        await new Promise(() => undefined);
      })
      .catch(reject);
    // Another window may already own connections; the page works either way.
    navigator.locks.query().then((state) => {
      if (state.held?.some((l) => l.name === OWNER_LOCK) && !owner) resolve();
    });
  });
  await elected;
  return { owner: () => owner };
}
