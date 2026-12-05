// Sleep Host: stop Strata and Ollama and suspend the PC now.
import { sleep } from "./lib/api";
import { withHud } from "./lib/run";

export default async function Command() {
  await withHud(sleep);
}
