// Preheat Strata: wake the PC and start Strata (the running preset, or else the first one).
import { wake } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(() => wake({ backend: "strata" }));
}
