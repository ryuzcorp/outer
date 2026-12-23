// `/console`: the app list, account hub and admin destinations. The
// island reads its runtime route (`?app=`, `?t=`, `?r=`, …) from the URL
// itself, so the prerendered HTML is the signed-out/empty shell the old
// Astro build emitted; the client re-syncs on mount.
import { Console } from "./_islands/console.tsx";

export default function ConsoleIndex() {
  return <Console />;
}
