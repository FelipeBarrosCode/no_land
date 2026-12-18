import { translate } from "../../lib/i18n";
import { useEffect, useRef, useState } from "react";
import { setup, type Run, type Attempt } from "./api";
import "./setup.css";

type Line = { seq: number; channel: string; time: number; text: string };
function Logs({ instance, attempt }: { instance: number; attempt: Attempt }) {
  const [lines, setLines] = useState<Line[]>([]);
  const [error, setError] = useState("");
  const terminal = useRef<HTMLPreElement>(null);
  const follow = useRef(true);
  useEffect(() => {
    let disposed = false,
      timer = 0,
      after = 0;
    async function load() {
      try {
        const page = await setup<Line[]>("logs", {
          instance_id: instance,
          attempt_id: attempt.id,
          after,
        });
        if (disposed) return;
        if (page.length) {
          after = page[page.length - 1].seq;
          setLines((old) => old.concat(page));
        }
        if (page.length || attempt.status === "running")
          timer = window.setTimeout(load, page.length ? 80 : 600);
      } catch (e) {
        if (!disposed) setError(String(e));
      }
    }
    setLines([]);
    void load();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [instance, attempt.id, attempt.status]);
  useEffect(() => {
    const el = terminal.current;
    if (el && follow.current) el.scrollTop = el.scrollHeight;
  }, [lines]);
  return (
    <pre
      ref={terminal}
      className="cs-terminal"
      onScroll={(e) => {
        const el = e.currentTarget;
        follow.current = el.scrollHeight - el.clientHeight - el.scrollTop < 35;
      }}
    >
      {error || (lines.length === 0 && "No output yet.")}
      {lines.map((l) => (
        <span key={l.seq} className={l.channel === "stderr" ? "cs-error" : ""}>
          <time>
            {new Date(l.time).toLocaleTimeString()} {l.channel}{" "}
          </time>
          {l.text}
        </span>
      ))}
    </pre>
  );
}

function Details({ run, refresh }: { run: Run; refresh: () => void }) {
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [chosen, setChosen] = useState("");
  const current =
    run.attempts.find((a) => a.id === chosen) ??
    run.attempts[run.attempts.length - 1];
  const running = run.status === "running";
  const interrupted = run.status === "interrupted";
  async function act(action: string, extra = {}) {
    setBusy(true);
    setError("");
    try {
      await setup(action, {
        instance_id: run.instance,
        run_id: run.id,
        ...extra,
      });
      setChosen("");
      refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="cs-stack">
      <div className="cs-row">
        <small>
          {run.origin} · {new Date(run.created).toLocaleString()} ·{" "}
          {run.validate
            ? translate("generated.a83eb174ac30a027")
            : translate("generated.a45cd4bd0998e568")}
        </small>
        {running ? (
          <button disabled={busy} onClick={() => act("cancel")}>
            {translate("generated.c17bac18b5a6250d")}
          </button>
        ) : (
          run.status !== "succeeded" && (
            <button disabled={busy} onClick={() => act("resume")}>
              {interrupted
                ? translate("generated.206608d290816b7e")
                : translate("generated.c26c18be57442db8")}
            </button>
          )
        )}
      </div>
      {run.steps.map((name, i) => {
        const attempts = run.attempts.filter((a) => a.position === i);
        const last = attempts[attempts.length - 1];
        return (
          <div key={i} className="cs-row">
            <span>
              {i + 1}. {name}
            </span>
            {!last && <small>{translate("generated.331551b0de4157c9")}</small>}
            {attempts.map((a, j) => (
              <button
                key={a.id}
                aria-pressed={current?.id === a.id}
                onClick={() => setChosen(a.id)}
              >
                #{j + 1} · {a.status} ·{" "}
                {Math.floor(((a.finished ?? Date.now()) - a.started) / 1000)}
                {translate("generated.043a718774c572bd")}
              </button>
            ))}
            {!running &&
              !interrupted &&
              last &&
              !["succeeded", "skipped"].includes(last.status) && (
                <>
                  <button
                    disabled={busy}
                    onClick={() => act("retry", { position: i })}
                  >
                    {translate("generated.942087cc2d41e013")}
                  </button>
                  <button
                    disabled={busy}
                    onClick={() => act("retry", { position: i, latest: true })}
                  >
                    {translate("generated.1a37be3491f79d5f")}
                  </button>
                  <button
                    disabled={busy}
                    onClick={() => act("skip", { position: i })}
                  >
                    {translate("generated.3d58b462cfe594a4")}
                  </button>
                </>
              )}
          </div>
        );
      })}
      {error && <p role="alert">{error}</p>}
      {current && (
        <>
          <small>
            {current.name} {translate("generated.c281c642339e1eb5")}{" "}
            {current.revision} · {current.interpreter}{" "}
            {translate("generated.f4bf9f7fcbedaba0")}{" "}
            {current.root && !run.validate
              ? translate("generated.4813494d137e1631")
              : run.user}{" "}
            {current.exitCode !== null && `· exit ${current.exitCode}`}
            {current.category && ` · ${current.category}`}
            {current.line !== null && ` · line ${current.line}`}
          </small>
          {current.message && <p className="cs-error">{current.message}</p>}
          <Logs key={current.id} instance={run.instance} attempt={current} />
        </>
      )}
    </div>
  );
}

function RunCard({
  run,
  initial,
  refresh,
}: {
  run: Run;
  initial: boolean;
  refresh: () => void;
}) {
  const [open, setOpen] = useState(initial);
  return (
    <details
      className="cs-box"
      open={open}
      onToggle={(e) => setOpen(e.currentTarget.open)}
    >
      <summary>
        #{run.instance} · {run.backend.toUpperCase()} ·{" "}
        {new Date(run.created).toLocaleString()} ·{" "}
        <b className={run.status === "succeeded" ? "cs-good" : "cs-warn"}>
          {run.status}
        </b>
      </summary>
      {open && <Details run={run} refresh={refresh} />}
    </details>
  );
}

export function History({
  instance,
  live = false,
}: {
  instance?: number;
  live?: boolean;
}) {
  const [runs, setRuns] = useState<Run[]>([]);
  const [cursor, setCursor] = useState<number>();
  const [error, setError] = useState("");
  const [rev, bump] = useState(0);
  useEffect(() => {
    let disposed = false,
      timer = 0;
    async function load() {
      try {
        const data = await setup<Run[]>("history", {
          instance_id: instance,
          before: cursor,
        });
        if (disposed) return;
        setRuns(data);
        if (data.some((r) => r.status === "running"))
          timer = window.setTimeout(load, 800);
      } catch (e) {
        if (!disposed) setError(String(e));
      }
    }
    void load();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [instance, cursor, live, rev]);
  return (
    <div className="cs-stack">
      {error && <p role="alert">{error}</p>}
      {!runs.length && !error && (
        <small>{translate("generated.de36050fe4c3088d")}</small>
      )}
      {runs.map((run, i) => (
        <RunCard
          key={run.id}
          run={run}
          initial={i === 0 || run.status === "running"}
          refresh={() => bump((n) => n + 1)}
        />
      ))}
      {!live && (
        <div className="cs-row">
          <button
            onClick={() => {
              setCursor(undefined);
              bump((n) => n + 1);
            }}
          >
            {translate("generated.8730d3c2022abf1f")}
          </button>
          {runs.length === 40 && (
            <button onClick={() => setCursor(runs[runs.length - 1].created)}>
              {translate("generated.5a0522cb269a08f8")}
            </button>
          )}
        </div>
      )}
    </div>
  );
}

export function SetupActivity() {
  const [target, setTarget] = useState<number>();
  const [expanded, expand] = useState(true);
  const [finished, setFinished] = useState("");
  const [failure, setFailure] = useState("");
  useEffect(() => {
    let disposed = false,
      timer = 0,
      last = "";
    async function watch() {
      try {
        const { active, last: result } = await setup<{
          active: { instance: number; id: string }[];
          last?: {
            instance: number;
            key: string;
            status: string;
            error?: string;
          };
        }>("active");
        if (disposed) return;
        const next = active[0];
        if (next && next.id !== last) {
          setTarget(next.instance);
          expand(true);
          setFinished("");
          setFailure("");
          last = next.id;
        }
        if (!next && result && result.key !== last) {
          setTarget(result.instance);
          setFinished(result.status);
          setFailure(result.error ?? "");
          expand(result.status !== "succeeded");
          last = result.key;
        }
      } catch {
        if (disposed) return;
      }
      timer = window.setTimeout(watch, 900);
    }
    void watch();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, []);
  if (!target) return null;
  return (
    <aside className="custom-setup cs-live cs-stack" data-mcp-human-only="true">
      <div className="cs-row">
        <strong>
          {translate("generated.ecde4bd659fc52cf")}
          {target} {finished}
        </strong>
        <button onClick={() => expand(!expanded)}>
          {expanded
            ? translate("generated.d72e311c4ddaf4ac")
            : translate("generated.f26efd3574998b71")}
        </button>
        {finished && (
          <button onClick={() => setTarget(undefined)}>
            {translate("generated.7d9eb7acb13e2462")}
          </button>
        )}
      </div>
      {failure && <p role="alert">{failure}</p>}
      {expanded && (
        <History key={`${target}-${finished}`} instance={target} live />
      )}
    </aside>
  );
}
