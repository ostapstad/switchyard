// Strata Monitor: `strata monitor --once` from the host, refreshed every few seconds.
import { Action, ActionPanel, Detail, Icon, openExtensionPreferences } from "@raycast/api";
import { getStatus, hostName, Status, wake } from "./lib/api";
import { usePolling } from "./lib/hooks";
import { monitorSnapshot, openMonitorInTerminal } from "./lib/pc";
import { withToast } from "./lib/run";

interface View {
  status: Status;
  /** The monitor's text; undefined while the PC sleeps or Strata isn't running. */
  screen?: string;
  /** Why there's no screen. */
  note?: string;
}

async function load(): Promise<View> {
  const status = await getStatus();
  if (!status.host_up) return { status, note: status.phase === "waking" ? `⏰ ${hostName(status)} is waking up…` : `💤 ${hostName(status)} is asleep.` };
  // No SSH while there's nothing to watch: Strata's monitor needs a running server.
  if (!status.strata_up && !status.strata_loading_model) return { status, note: "Strata isn't running.\nPreheat it (⌘P) to watch it load." };
  try {
    return { status, screen: await monitorSnapshot() };
  } catch (e) {
    const why = e instanceof Error ? e.message : String(e);
    return { status, note: `Couldn't read Strata's monitor over SSH:\n\n\`\`\`\n${why}\n\`\`\`` };
  }
}

export default function Command() {
  const { data, error, isLoading, refresh } = usePolling<View>(load, 3_000);
  const s = data?.status;

  const markdown = error
    ? `## Can't read the proxy\n\n${error}`
    : data?.screen !== undefined
      ? "```\n" + data.screen + "\n```"
      : data?.note
        ? `## ${data.note.split("\n")[0]}\n\n${data.note.split("\n").slice(1).join("\n")}`
        : "";

  return (
    <Detail
      isLoading={isLoading}
      navigationTitle={s ? `Strata Monitor · ${s.message.split("\n")[0]}` : "Strata Monitor"}
      markdown={markdown}
      actions={
        <ActionPanel>
          <Action title="Refresh" icon={Icon.ArrowClockwise} shortcut={{ modifiers: ["cmd"], key: "r" }} onAction={refresh} />
          <Action
            title="Open Full Monitor in Terminal"
            icon={Icon.Terminal}
            shortcut={{ modifiers: ["cmd"], key: "t" }}
            onAction={() => withToast("Opening the monitor…", openMonitorInTerminal)}
          />
          {!s?.strata_up && (
            <Action
              title="Preheat Strata"
              icon={Icon.Bolt}
              shortcut={{ modifiers: ["cmd"], key: "p" }}
              onAction={() => withToast("Preheating Strata…", () => wake({ backend: "strata" }), refresh)}
            />
          )}
          {s && !s.host_up && (
            <Action
              title={`Wake ${hostName(s)}`}
              icon={Icon.Sun}
              shortcut={{ modifiers: ["cmd"], key: "w" }}
              onAction={() => withToast("Waking…", () => wake({ backend: "none" }), refresh)}
            />
          )}
          <Action title="Open Extension Settings" icon={Icon.Gear} onAction={openExtensionPreferences} />
        </ActionPanel>
      }
    />
  );
}
