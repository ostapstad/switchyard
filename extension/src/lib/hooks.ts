import { useCallback, useEffect, useRef, useState } from "react";

/**
 * Run `load` now and every `everyMs` while the view is open. A refresh asked for
 * while one is running runs right after it (an action's result is never skipped).
 * `data` keeps the last good result; `error` says the latest attempt failed.
 */
export function usePolling<T>(load: () => Promise<T>, everyMs: number) {
  const [data, setData] = useState<T>();
  const [error, setError] = useState<string>();
  const [isLoading, setLoading] = useState(true);
  const busy = useRef(false);
  const again = useRef(false);
  const alive = useRef(true);
  const loadRef = useRef(load);
  loadRef.current = load;

  const refresh = useCallback(async () => {
    if (busy.current) {
      again.current = true;
      return;
    }
    busy.current = true;
    try {
      do {
        again.current = false;
        try {
          const d = await loadRef.current();
          if (alive.current) {
            setData(d);
            setError(undefined);
          }
        } catch (e) {
          if (alive.current) setError(e instanceof Error ? e.message : String(e));
        }
      } while (again.current && alive.current);
    } finally {
      busy.current = false;
      if (alive.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    alive.current = true;
    refresh();
    const t = setInterval(refresh, everyMs);
    return () => {
      alive.current = false;
      clearInterval(t);
    };
  }, [refresh, everyMs]);

  return { data, error, isLoading, refresh };
}

/** Refresh now and again a little later, for actions the proxy finishes in the background. */
export function refreshSoon(refresh: () => void, laterMs = [2_000, 6_000]) {
  refresh();
  for (const ms of laterMs) setTimeout(refresh, ms);
}
