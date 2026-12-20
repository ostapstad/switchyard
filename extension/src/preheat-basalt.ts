// Preheat Basalt: wake the PC and start Basalt (loading the loaded or first model).
import { wake } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(() => wake({ backend: "basalt" }));
}
