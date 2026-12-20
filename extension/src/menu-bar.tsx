// Menu Bar: the PC's state in the menu bar (Open WebUI's logo), with its models and actions.
import { Icon, launchCommand, LaunchType, MenuBarExtra, openExtensionPreferences, showHUD } from "@raycast/api";
import { useEffect, useState } from "react";
import {
  ejectAll,
  getModels,
  getStatus,
  headline,
  hostName,
  humanSecs,
  keepAwake,
  modelState,
  Models,
  purge,
  Reply,
  sleep,
  Status,
  title,
  wake,
} from "./lib/api";
import { openMonitorInTerminal } from "./lib/pc";

async function hud(act: () => Promise<Reply>) {
  try {
    const r = await act();
    await showHUD(r.ok ? r.message.split("\n")[0] : `❌ ${r.message.split("\n")[0]}`);
  } catch (e) {
    await showHUD(`❌ ${e instanceof Error ? e.message : String(e)}`);
  }
}

function open(name: string) {
  return () => launchCommand({ name, type: LaunchType.UserInitiated }).catch(() => undefined);
}

export default function Command() {
  const [s, setStatus] = useState<Status>();
  const [m, setModels] = useState<Models>();
  const [error, setError] = useState<string>();
  const [isLoading, setLoading] = useState(true);

  useEffect(() => {
    Promise.all([getStatus(), getModels()])
      .then(([st, mo]) => {
        setStatus(st);
        setModels(mo);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)))
      .finally(() => setLoading(false));
  }, []);

  // Open WebUI's logo (black on light menu bars, white on dark); the state is the title.
  const icon = { source: { light: "menubar.png", dark: "menubar-dark.png" } };
  // A title only when something is loaded or happening: an asleep PC stays a bare icon.
  const label = error ? "⚠️" : s && s.host_up ? headline(s) : s && s.phase === "waking" ? "Waking…" : undefined;
  const sleepIn = s ? (s.eject_suspend_in_secs ?? s.suspend_in_secs) : null;

  return (
    <MenuBarExtra icon={icon} title={label} tooltip={s?.message ?? "Switchyard"} isLoading={isLoading}>
      {error && (
        <MenuBarExtra.Section>
          <MenuBarExtra.Item title="Can't read the proxy" icon={Icon.Warning} />
          <MenuBarExtra.Item title={error.slice(0, 80)} />
          <MenuBarExtra.Item title="Open Extension Settings…" icon={Icon.Gear} onAction={openExtensionPreferences} />
        </MenuBarExtra.Section>
      )}
      {s && (
        <MenuBarExtra.Section title="Switchyard">
          {statusLines(s.message).map((line, i) => (
            <MenuBarExtra.Item key={i} title={line} />
          ))}
          {s.last_error && (
            <MenuBarExtra.Item
              title={`Last error: ${short(s.last_error.split("\n")[0], 70)}`}
              tooltip={s.last_error}
              icon={Icon.Warning}
              onAction={open("status")}
            />
          )}
        </MenuBarExtra.Section>
      )}
      {m && (m.strata.length > 0 || m.basalt.length > 0 || m.ollama.length > 0) && (
        <MenuBarExtra.Section>
          <MenuBarExtra.Submenu title="Preheat" icon={Icon.Bolt}>
            {m.strata.length > 0 && (
              <MenuBarExtra.Section title="Strata">
                {m.strata.map((id) => (
                  <ModelItem key={`s:${id}`} id={id} backend="strata" s={s} m={m} />
                ))}
              </MenuBarExtra.Section>
            )}
            {m.basalt.length > 0 && (
              <MenuBarExtra.Section title="Basalt">
                {m.basalt.map((id) => (
                  <ModelItem key={`b:${id}`} id={id} backend="basalt" s={s} m={m} />
                ))}
              </MenuBarExtra.Section>
            )}
            {m.ollama.length > 0 && (
              <MenuBarExtra.Section title="Ollama">
                {m.ollama.map((id) => (
                  <ModelItem key={`o:${id}`} id={id} backend="ollama" s={s} m={m} />
                ))}
              </MenuBarExtra.Section>
            )}
          </MenuBarExtra.Submenu>
          <MenuBarExtra.Item title="Preheat Strata" icon={Icon.ComputerChip} onAction={() => hud(() => wake({ backend: "strata" }))} />
          <MenuBarExtra.Item title="Preheat Basalt" icon={Icon.Mountain} onAction={() => hud(() => wake({ backend: "basalt" }))} />
        </MenuBarExtra.Section>
      )}
      <MenuBarExtra.Section>
        {s && !s.host_up && <MenuBarExtra.Item title={`Wake ${hostName(s)}`} icon={Icon.Sun} onAction={() => hud(() => wake({ backend: "none" }))} />}
        {s && (s.strata_loaded || (s.basalt_loaded && s.basalt_loaded.length > 0) || s.ollama_loaded.length > 0) && (
          <MenuBarExtra.Item title="Eject All Models" icon={Icon.Eject} onAction={() => hud(() => ejectAll())} />
        )}
        {s && s.host_up && (s.keep_awake || sleepIn != null) && (
          <MenuBarExtra.Item
            title={s.keep_awake ? "Resume sleep countdown" : "Cancel sleep countdown"}
            subtitle={s.keep_awake ? "the PC stays awake until you sleep it" : undefined}
            icon={Icon.Clock}
            onAction={() => hud(() => keepAwake(s?.keep_awake !== true))}
          />
        )}
        {s && s.host_up && (
          <MenuBarExtra.Item
            title={`Sleep ${hostName(s)}`}
            subtitle={sleepIn != null ? `(sleeps in ${humanSecs(sleepIn)} anyway)` : undefined}
            icon={Icon.Moon}
            onAction={() => hud(sleep)}
          />
        )}
      </MenuBarExtra.Section>
      <MenuBarExtra.Section>
        <MenuBarExtra.Item title="Status…" icon={Icon.Info} onAction={open("status")} />
        <MenuBarExtra.Item title="Strata Monitor…" icon={Icon.Gauge} onAction={open("monitor")} />
        <MenuBarExtra.Item title="Basalt Monitor…" icon={Icon.Gauge} onAction={open("basalt-monitor")} />
        <MenuBarExtra.Item title="Strata Monitor in Terminal" icon={Icon.Terminal} onAction={() => hud(openMonitorInTerminal)} />
        <MenuBarExtra.Item title="Refresh Model Lists" icon={Icon.Repeat} onAction={() => hud(purge)} />
      </MenuBarExtra.Section>
    </MenuBarExtra>
  );
}

function ModelItem({ id, backend, s, m }: { id: string; backend: "strata" | "basalt" | "ollama"; s?: Status; m: Models }) {
  const state = modelState(s, id, backend);
  const mark = state === "ready" ? "● " : state === "loading" ? "◐ " : state === "running" ? "○ " : "";
  const both = [m.strata, m.basalt, m.ollama].filter((l) => l.includes(id)).length > 1;
  return (
    <MenuBarExtra.Item
      title={`${mark}${title(m, id)}`}
      tooltip={state === "idle" ? id : `${id}: ${state}`}
      onAction={() => hud(() => wake({ model: id, backend: both ? backend : undefined }))}
    />
  );
}

/** The status message without its error part (shown once, shortened, below it). */
function statusLines(message: string): string[] {
  const lines = message.split("\n");
  const err = lines.findIndex((l) => l.startsWith("⚠️"));
  return err < 0 ? lines : lines.slice(0, err);
}

function short(t: string, n: number): string {
  return t.length > n ? t.slice(0, n - 1) + "…" : t;
}
