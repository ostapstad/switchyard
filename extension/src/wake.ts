// Wake Host: wake the PC without starting a model.
import { wake } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(() => wake({ backend: "none" }));
}
