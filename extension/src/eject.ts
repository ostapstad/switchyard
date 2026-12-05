// Eject All Models: free Strata's and Ollama's GPU memory (the PC then sleeps after the grace period).
import { ejectAll } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(() => ejectAll());
}
