// Preheat Model by Name: the model typed in the launcher, with an optional Ollama context size.
import { LaunchProps, showHUD } from "@raycast/api";
import { wake } from "./lib/api";
import { withHud } from "./lib/run";

/** "64k", "64K", "1.5k" and "65536" → tokens; "" → undefined; anything else → null. */
export function parseContext(raw: string): number | undefined | null {
  const t = raw.trim().toLowerCase();
  if (!t) return undefined;
  const m = /^(\d+(?:\.\d+)?)\s*(k?)$/.exec(t);
  if (!m) return null;
  const n = Math.round(Number(m[1]) * (m[2] ? 1024 : 1));
  return n > 0 ? n : null;
}

export default async function Command(props: LaunchProps<{ arguments: { model: string; context?: string } }>) {
  const model = (props.arguments.model || "").trim();
  if (!model) {
    await showHUD("❌ Type a model name");
    return;
  }
  const ctx = parseContext(props.arguments.context || "");
  if (ctx === null) {
    await showHUD("❌ Context: a number of tokens, like 65536 or 64k");
    return;
  }
  await withHud(() => wake({ model, numCtx: ctx === undefined ? undefined : String(ctx) }));
}
