// Running an action: a toast in views, a HUD in no-view commands.
import { showHUD, showToast, Toast } from "@raycast/api";
import { errorMark, getStatus, hostName, humanSecs, Reply, wake, waitReady } from "./api";

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** First line of the proxy's message (status replies span several lines). */
function firstLine(t: string): string {
  return t.split("\n")[0];
}

/** In a view: a progress toast, then the proxy's own reply. */
export async function withToast(title: string, act: () => Promise<Reply>, after?: () => void): Promise<boolean> {
  const toast = await showToast({ style: Toast.Style.Animated, title });
  try {
    const r = await act();
    toast.style = r.ok ? Toast.Style.Success : Toast.Style.Failure;
    toast.title = firstLine(r.message);
    const rest = r.message.split("\n").slice(1).join(" · ");
    toast.message = rest || undefined;
    return r.ok;
  } catch (e) {
    toast.style = Toast.Style.Failure;
    toast.title = errorText(e);
    return false;
  } finally {
    after?.();
  }
}

/** In a no-view command: the proxy's reply as a HUD. */
export async function withHud(act: () => Promise<Reply>): Promise<void> {
  try {
    const r = await act();
    await showHUD(r.ok ? firstLine(r.message) : `❌ ${firstLine(r.message)}`);
  } catch (e) {
    await showHUD(`❌ ${errorText(e)}`);
  }
}

/** Preheat a model, then keep a toast counting until it answers. */
export async function preheatAndWait(
  id: string,
  label: string,
  opts: { numCtx?: string; backend?: "ollama" | "strata" } = {},
  after?: () => void,
): Promise<void> {
  const toast = await showToast({ style: Toast.Style.Animated, title: `Preheating ${label}…` });
  try {
    const before = errorMark(await getStatus());
    const r = await wake({ model: id, numCtx: opts.numCtx, backend: opts.backend });
    if (!r.ok) {
      toast.style = Toast.Style.Failure;
      toast.title = firstLine(r.message);
      return;
    }
    after?.();
    await waitReady(
      id,
      (secs, s) => {
        toast.title = `Waiting for ${label}… ${humanSecs(secs)}`;
        toast.message = s.host_up ? phaseText(s.phase) : `Waking ${hostName(s)}`;
      },
      before,
    );
    toast.style = Toast.Style.Success;
    toast.title = `${label} is ready`;
    toast.message = undefined;
  } catch (e) {
    toast.style = Toast.Style.Failure;
    toast.title = `${label} didn't start`;
    toast.message = errorText(e);
  } finally {
    after?.();
  }
}

export function phaseText(phase: string): string {
  return phase === "idle" ? "" : phase.charAt(0).toUpperCase() + phase.slice(1);
}
