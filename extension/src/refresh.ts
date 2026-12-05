// Refresh Model Lists: forget the cached lists and read the Strata presets again.
import { purge } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(purge);
}
