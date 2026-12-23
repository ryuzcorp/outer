// `/console/app`: the single-app shell (deep links, the app picker and
// the service worker era's old entry point). Same island as `/console` —
// the route decider lives in `_islands/route.ts` via the URL query.
import { Console } from "./_islands/console.tsx";

export default function ConsoleApp() {
  return <Console />;
}
