// Strata Monitor in Terminal: wake the PC if needed, then open `strata monitor` over SSH.
import { showHUD, showToast, Toast } from "@raycast/api";
import { getStatus, hostName, wake } from "./lib/api";
import { openMonitorInTerminal } from "./lib/pc";
import { withHud } from "./lib/run";

export default async function Command() {
  try {
    if (!(await getStatus()).host_up) {
      const r = await wake({ backend: "none" });
      if (!r.ok) {
        await showHUD(`❌ ${r.message.split("\n")[0]}`);
        return;
      }
      const toast = await showToast({ style: Toast.Style.Animated, title: `Waking ${hostName()}…` });
      const start = Date.now();
      while (!(await getStatus()).host_up) {
        if (Date.now() - start > 180_000) {
          toast.hide();
          await showHUD(`❌ ${hostName()} didn't wake within 3 min`);
          return;
        }
        await new Promise((r) => setTimeout(r, 2000));
      }
      toast.hide();
    }
  } catch (e) {
    await showHUD(`❌ ${e instanceof Error ? e.message : String(e)}`);
    return;
  }
  await withHud(openMonitorInTerminal);
}
