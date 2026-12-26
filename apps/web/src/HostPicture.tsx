import { useState, useSyncExternalStore } from "react";
import type { Client } from "@socium/client";
import type { HostImage } from "@socium/client/protocol";

/** The picture as a `blob:` URL while someone watches; null while it loads. */
type PictureView = { url: string | null; failed: boolean };

/** Fetches a picture when the first listener comes, and lets go of it when the last leaves. */
function createPicture(client: Client, file: string) {
  let view: PictureView = { url: null, failed: false };
  let controller: AbortController | undefined;
  const listeners = new Set<() => void>();

  function set(next: PictureView) {
    view = next;
    for (const listener of listeners) listener();
  }

  async function load(signal: AbortSignal) {
    try {
      const blob = await client.image(file, { signal });
      if (!signal.aborted) set({ url: URL.createObjectURL(blob), failed: false });
    } catch {
      if (!signal.aborted) set({ url: null, failed: true });
    }
  }

  return {
    getSnapshot: () => view,
    subscribe(listener: () => void) {
      listeners.add(listener);
      if (!controller) {
        controller = new AbortController();
        void load(controller.signal);
      }
      return () => {
        listeners.delete(listener);
        if (listeners.size) return;
        controller?.abort();
        controller = undefined;
        if (view.url) URL.revokeObjectURL(view.url);
        view = { url: null, failed: false };
      };
    },
  };
}

/**
 * A picture from the host, which opens in full in a new tab. It is fetched
 * with the access token, which an `img` cannot send. Give it the file as its
 * `key`, so another picture starts afresh.
 */
export function HostPicture({ client, image, label }: { client: Client; image: HostImage; label: string }) {
  const { file, width, height } = image;
  const [picture] = useState(() => createPicture(client, file));
  const { url, failed } = useSyncExternalStore(picture.subscribe, picture.getSnapshot);

  if (failed) return <p className="picture-missing">This picture is not available.</p>;
  return (
    <a className="picture" href={url ?? undefined} target="_blank" rel="noreferrer" style={{ aspectRatio: `${width} / ${height}` }}>
      {url && <img src={url} width={width} height={height} alt={label} />}
    </a>
  );
}
