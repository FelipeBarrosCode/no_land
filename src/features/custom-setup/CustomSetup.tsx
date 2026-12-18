import { translate } from "../../lib/i18n";
import { listen } from "@tauri-apps/api/event";
import { useEffect, useRef, useState } from "react";
import CodeMirror from "@uiw/react-codemirror";
import { oneDark } from "@codemirror/theme-one-dark";
import { StreamLanguage } from "@codemirror/language";
import { shell } from "@codemirror/legacy-modes/mode/shell";
import { python } from "@codemirror/lang-python";
import type { ProvisionedServerState } from "../../lib/types";
import {
  setup,
  newStep,
  download,
  backup,
  restore,
  type Queue,
  type Step,
} from "./api";
import { History } from "./History";

const languages = {
  bash: StreamLanguage.define(shell),
  sh: StreamLanguage.define(shell),
  python: python(),
};
const extension = (s: Step) => (s.interpreter === "python" ? "py" : "sh");
const tabs = ["Steps", "History", "Machine reference", "Backup"] as const;

export function CustomSetup({
  servers,
  initial,
}: {
  servers: ProvisionedServerState[];
  initial?: number;
}) {
  const [queue, setQueue] = useState<Queue>();
  const [draft, edit] = useState<Step>();
  const [tab, setTab] = useState<(typeof tabs)[number]>(
    initial ? "History" : "Steps",
  );
  const [preview, filter] = useState<"all" | "docker" | "kvm">("all");
  const [machine, select] = useState(initial ?? servers[0]?.instanceId);
  const [docs, setDocs] = useState("");
  const [probe, setProbe] = useState("");
  const [pass, setPass] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  const drag = useRef<number | null>(null);
  async function perform(fn: () => Promise<void>) {
    setBusy(true);
    setNotice("");
    setError("");
    try {
      await fn();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  const load = () =>
    perform(async () => {
      setQueue(await setup<Queue>("list"));
      setDocs(await setup<string>("docs"));
    });
  useEffect(() => {
    void load();
  }, []);
  const editing = !!draft;
  useEffect(() => {
    // Keep the original revision while editing so concurrent changes conflict on save.
    if (editing || busy || !queue) return;
    let disposed = false;
    const refresh = async () => {
      try {
        const latest = await setup<Queue>("list");
        if (!disposed && latest.revision > queue.revision) {
          setQueue(latest);
          setNotice("");
        }
      } catch (e) {
        if (!disposed) setError(String(e));
      }
    };
    const subscription = listen<number>(
      "custom-setup:changed",
      ({ payload }) => {
        if (payload > queue.revision) void refresh();
      },
    )
      .then((unlisten) => {
        if (!disposed) void refresh();
        return unlisten;
      })
      .catch(() => undefined);
    window.addEventListener("focus", refresh);
    return () => {
      disposed = true;
      window.removeEventListener("focus", refresh);
      void subscription.then((unlisten) => unlisten?.());
    };
  }, [editing, busy, queue]);
  if (!queue)
    return (
      <div className="custom-setup">
        {error || "Loading setup…"}
        {error && (
          <button onClick={load}>
            {translate("generated.bdc090ec61e3fcfc")}
          </button>
        )}
      </div>
    );
  const steps = queue.steps;
  const save = (changes: Partial<Queue>) =>
    perform(async () => {
      setQueue(await setup<Queue>("save", { queue: { ...queue, ...changes } }));
      edit(undefined);
      setNotice("Saved for future rentals.");
    });
  function move(from: number, to: number) {
    if (from === to || to < 0 || to >= steps.length) return;
    const sorted = [...steps];
    sorted.splice(to, 0, ...sorted.splice(from, 1));
    void save({ steps: sorted });
  }
  function run(action: "run" | "validate", step?: Step) {
    void perform(async () => {
      await setup(action, {
        instance_id: machine,
        step,
        revision: queue?.revision,
      });
      setNotice("Started. See live output and History.");
    });
  }
  const pick = (
    <label>
      {translate("generated.8f1cc42d7c1ceb0c")}
      <select
        value={machine ?? 0}
        onChange={(e) => {
          select(Number(e.target.value));
          setProbe("");
        }}
      >
        <option value={0}>{translate("generated.05e12f0920cef66c")}</option>
        {initial && !servers.some((s) => s.instanceId === initial) && (
          <option value={initial}>#{initial}</option>
        )}
        {servers.map((s) => (
          <option key={s.instanceId} value={s.instanceId}>
            #{s.instanceId} · {s.executionBackend} · {s.status}
          </option>
        ))}
      </select>
    </label>
  );
  const controls = (s: Step) => (
    <div className="cs-row">
      {(["kvm", "docker", "enabled"] as const).map((key) => (
        <label className="cs-toggle" key={key}>
          <input
            type="checkbox"
            checked={s[key]}
            onChange={() => {
              const changed = { ...s, [key]: !s[key] };
              if (draft) edit(changed);
              else
                void save({ steps: steps.map((t) => (s === t ? changed : t)) });
            }}
          />
          {key === "kvm"
            ? translate("generated.d27c7d202f214eaa")
            : key === "docker"
              ? translate("generated.e6169e958b37ce86")
              : translate("generated.92c1cdfdf4cb9cf6")}
        </label>
      ))}
    </div>
  );
  return (
    <section className="custom-setup cs-stack" data-mcp-human-only="true">
      <h2 className="font-display text-neon-cyan">
        {translate("generated.92fafa355b150697")}
      </h2>
      <p>{translate("generated.8cfb59fb23076adc")}</p>
      <div className="cs-row">
        {tabs.map((t) => (
          <button
            key={t}
            aria-pressed={tab === t}
            onClick={() => {
              setTab(t);
              setNotice("");
              setError("");
            }}
          >
            {t}
          </button>
        ))}
      </div>
      {error && (
        <div role="alert">
          {error}{" "}
          <button onClick={load}>
            {translate("generated.fb2bfdc57bb6382c")}
          </button>
        </div>
      )}
      {notice && (
        <p role="status" className="cs-good">
          {notice}
        </p>
      )}
      <fieldset disabled={busy} className="cs-stack">
        {tab === "Steps" &&
          (draft ? (
            <>
              <div className="cs-row">
                <h3>
                  {steps.some((s) => s.id === draft.id)
                    ? translate("generated.c5279a315f406bad")
                    : translate("generated.53ece783f8335513")}
                </h3>
                <button onClick={() => edit(undefined)}>
                  {translate("generated.19766ed6ccb2f4a3")}
                </button>
                <button
                  className="cs-primary"
                  onClick={() =>
                    save({
                      steps: steps.some((s) => s.id === draft.id)
                        ? steps.map((s) => (s.id === draft.id ? draft : s))
                        : [...steps, draft],
                      enabled: steps.length === 0 || queue.enabled,
                    })
                  }
                >
                  {translate("generated.338bbaaeca6f6459")}
                </button>
              </div>
              <label>
                {translate("generated.dcd1d5223f73b3a9")}
                <input
                  value={draft.name}
                  maxLength={160}
                  placeholder={translate("generated.a83c43d766466463")}
                  onChange={(e) => edit({ ...draft, name: e.target.value })}
                />
              </label>
              <label>
                {translate("generated.526e0087cc3f254d")}
                <input
                  value={draft.description}
                  onChange={(e) =>
                    edit({ ...draft, description: e.target.value })
                  }
                />
              </label>
              {controls(draft)}
              <div className="cs-row">
                <label>
                  {translate("generated.3a89716d5dfe6a0c")}
                  <select
                    value={draft.interpreter}
                    onChange={(e) =>
                      edit({
                        ...draft,
                        interpreter: e.target.value as Step["interpreter"],
                      })
                    }
                  >
                    <option value="bash">
                      {translate("generated.d1e9567da9a8a4b0")}
                    </option>
                    <option value="sh">
                      {translate("generated.59d1f0b36d447504")}
                    </option>
                    <option value="python">
                      {translate("generated.d791739741f4294d")}
                    </option>
                  </select>
                </label>
                <label>
                  {translate("generated.3dbf75bd32041701")}
                  <select
                    value={draft.root ? "root" : "user"}
                    onChange={(e) =>
                      edit({ ...draft, root: e.target.value === "root" })
                    }
                  >
                    <option value="user">
                      {translate("generated.eedd414c63ba3d06")}
                    </option>
                    <option value="root">
                      {translate("generated.f35a76d45dc1004b")}
                    </option>
                  </select>
                </label>
                <label>
                  {translate("generated.8eb7ad1f242c8c49")}
                  <input
                    type="number"
                    min={1}
                    max={86400}
                    value={draft.timeout}
                    onChange={(e) =>
                      edit({ ...draft, timeout: +e.target.value })
                    }
                  />
                </label>
                <label>
                  {translate("generated.ef21130cc848a5f6")}
                  <input
                    type="number"
                    min={0}
                    max={5}
                    value={draft.retries}
                    onChange={(e) =>
                      edit({ ...draft, retries: +e.target.value })
                    }
                  />
                </label>
                <label>
                  {translate("generated.0af465ef42c0d3a5")}
                  <select
                    value={draft.stopOnError ? "stop" : "continue"}
                    onChange={(e) =>
                      edit({ ...draft, stopOnError: e.target.value === "stop" })
                    }
                  >
                    <option value="continue">
                      {translate("generated.dd3ee6a67f790d5e")}
                    </option>
                    <option value="stop">
                      {translate("generated.dafc444796fc3edc")}
                    </option>
                  </select>
                </label>
              </div>
              <CodeMirror
                aria-label={translate("generated.eefbc0a1069a30d2")}
                theme={oneDark}
                height="320px"
                value={draft.script}
                extensions={[languages[draft.interpreter]]}
                onChange={(script) => edit((old) => old && { ...old, script })}
              />
              <small>{translate("generated.6549e39f505de7b7")}</small>
              <div className="cs-row">
                {pick}
                <button
                  disabled={!machine}
                  onClick={() => run("validate", draft)}
                >
                  {translate("generated.132386e74d1330be")}
                </button>
                <button disabled={!machine} onClick={() => run("run", draft)}>
                  {translate("generated.e3367c8dade53a4c")}
                  {draft.root
                    ? ` ${translate("generated.bc4fb08f7a85c5b1")}`
                    : ""}
                </button>
              </div>
            </>
          ) : (
            <>
              <div className="cs-row">
                <label className="cs-toggle">
                  <input
                    type="checkbox"
                    checked={queue.enabled}
                    onChange={() => save({ enabled: !queue.enabled })}
                  />
                  {translate("generated.aafe73adbd664352")}
                </label>
                <button
                  className="cs-primary"
                  onClick={() => {
                    setNotice("");
                    edit(newStep());
                  }}
                >
                  {translate("generated.b86897c127f34ad3")}
                </button>
                <label className="cs-file">
                  {translate("generated.183262d2bc6597b0")}
                  <input
                    type="file"
                    multiple
                    accept=".sh,.bash,.py,.txt"
                    onChange={(e) => {
                      const files = Array.from(e.target.files ?? []);
                      e.target.value = "";
                      void perform(async () => {
                        const added = await Promise.all(
                          files.map(async (f) => ({
                            ...newStep(
                              f.name,
                              await f.text(),
                              f.name.endsWith(".py") ? "python" : "bash",
                            ),
                            enabled: false,
                          })),
                        );
                        setQueue(
                          await setup<Queue>("save", {
                            queue: { ...queue, steps: [...steps, ...added] },
                          }),
                        );
                        setNotice(
                          "Imported disabled. Review each script before enabling.",
                        );
                      });
                    }}
                  />
                </label>
              </div>
              <div className="cs-row">
                <small>{translate("generated.0df6f1cad36c49da")}</small>
                {(["all", "kvm", "docker"] as const).map((b) => (
                  <button
                    key={b}
                    aria-pressed={preview === b}
                    onClick={() => filter(b)}
                  >
                    {b === "all"
                      ? translate("generated.583f8470dff836ff")
                      : b === "kvm"
                        ? translate("generated.ae6a6a4844c68963")
                        : translate("generated.a0b7f420f352b4b2")}
                  </button>
                ))}
              </div>
              {preview !== "all" && (
                <small>
                  {
                    steps.filter(
                      (s) => queue.enabled && s.enabled && s[preview],
                    ).length
                  }{" "}
                  {translate("generated.3af25f7d65c5a523")}
                </small>
              )}
              {!steps.length && (
                <p className="cs-box">
                  {translate("generated.94d431d05667cd96")}
                </p>
              )}
              {steps.map((s, i) =>
                preview !== "all" &&
                (!queue.enabled || !s.enabled || !s[preview]) ? null : (
                  <article
                    key={s.id}
                    className="cs-box cs-stack"
                    draggable={preview === "all"}
                    onDragStart={() => {
                      drag.current = i;
                    }}
                    onDragEnd={() => {
                      drag.current = null;
                    }}
                    onDragOver={(e) => e.preventDefault()}
                    onDrop={() => {
                      if (drag.current !== null) move(drag.current, i);
                    }}
                  >
                    <div className="cs-row">
                      <strong>
                        {i + 1}. {s.name}
                      </strong>
                      <small>
                        {s.interpreter} ·{" "}
                        {s.root
                          ? translate("generated.e7d3e769f3f593da")
                          : translate("generated.eedd414c63ba3d06")}{" "}
                        · {s.timeout}
                        {translate("generated.c2d3f07805f1c453")} {s.retries}{" "}
                        {translate("generated.1c8347767bcb6396")}{" "}
                        {s.stopOnError
                          ? translate("generated.858e4ba7a29fd38b")
                          : translate("generated.31fbef162594de01")}
                      </small>
                    </div>
                    {s.description && <p>{s.description}</p>}
                    {preview === "all" && (
                      <>
                        {controls(s)}
                        <div className="cs-row">
                          <button
                            disabled={!i}
                            aria-label={translate("generated.c66feb5eb8f217c7")}
                            onClick={() => move(i, i - 1)}
                          >
                            ↑
                          </button>
                          <button
                            disabled={i === steps.length - 1}
                            aria-label={translate("generated.40bb50da160cdc21")}
                            onClick={() => move(i, i + 1)}
                          >
                            ↓
                          </button>
                          <button
                            onClick={() => {
                              edit(s);
                              setNotice("");
                            }}
                          >
                            {translate("generated.464c4ffd019e1e96")}
                          </button>
                          <button
                            onClick={() =>
                              edit({
                                ...s,
                                id: crypto.randomUUID(),
                                name: `${s.name} copy`,
                                revision: 0,
                              })
                            }
                          >
                            {translate("generated.02cdaabfca805d6a")}
                          </button>
                          <button
                            onClick={() =>
                              download(`${s.name}.${extension(s)}`, s.script)
                            }
                          >
                            {translate("generated.3664895579f0a7e6")}
                          </button>
                          <button
                            onClick={() => {
                              if (window.confirm(`Delete ${s.name}?`))
                                void save({
                                  steps: steps.filter((t) => t !== s),
                                });
                            }}
                          >
                            {translate("generated.e2d0a54968ead24e")}
                          </button>
                        </div>
                      </>
                    )}
                  </article>
                ),
              )}
              {queue.enabled && steps.length > 0 && (
                <div className="cs-row">
                  {pick}
                  <button disabled={!machine} onClick={() => run("run")}>
                    {translate("generated.23737d2c69783c77")}
                  </button>
                </div>
              )}
            </>
          ))}
        {tab === "History" && (
          <>
            <div className="cs-row">
              {pick}
              <label>
                {translate("generated.f4a9b4a5725e63bb")}
                <input
                  key={queue.retentionDays}
                  type="number"
                  min={1}
                  max={365}
                  defaultValue={queue.retentionDays}
                  onBlur={(e) => {
                    if (+e.target.value !== queue.retentionDays)
                      void save({ retentionDays: +e.target.value });
                  }}
                />
              </label>
            </div>
            <History key={machine} instance={machine || undefined} />
          </>
        )}
        {tab === "Machine reference" && (
          <>
            <div className="cs-row">
              {pick}
              <button
                disabled={!machine}
                onClick={() =>
                  perform(async () =>
                    setProbe(
                      JSON.stringify(
                        await setup("environment", { instance_id: machine }),
                        null,
                        2,
                      ),
                    ),
                  )
                }
              >
                {translate("generated.b4699ee8628968aa")}
              </button>
            </div>
            {probe && <pre className="cs-terminal">{probe}</pre>}
            {docs
              .split("\n## ")
              .slice(1)
              .map((section) => {
                const [heading, ...body] = section.split("\n");
                return (
                  <details className="cs-box" key={heading}>
                    <summary>{heading}</summary>
                    <p className="whitespace-pre-wrap">{body.join("\n")}</p>
                  </details>
                );
              })}
          </>
        )}
        {tab === "Backup" && (
          <>
            <p>{translate("generated.0825acd927a7cf01")}</p>
            <label>
              {translate("generated.1a4a217282925722")}
              <input
                type="password"
                autoComplete="new-password"
                value={pass}
                onChange={(e) => setPass(e.target.value)}
              />
            </label>
            <div className="cs-row">
              <button
                onClick={() =>
                  perform(async () => {
                    await backup(queue, pass);
                    setPass("");
                  })
                }
              >
                {translate("generated.2d2c38e34cc70705")}
              </button>
              <label className="cs-file">
                {translate("generated.6da1c554212cfc98")}
                <input
                  type="file"
                  accept=".noland"
                  onChange={(e) => {
                    const file = e.target.files?.[0];
                    e.target.value = "";
                    if (!file) return;
                    void perform(async () => {
                      const q = await restore(file, pass);
                      const added = q.steps.map((s) => ({
                        ...s,
                        id: crypto.randomUUID(),
                        enabled: false,
                      }));
                      setQueue(
                        await setup<Queue>("save", {
                          queue: {
                            ...queue,
                            steps: [...steps, ...added],
                            retentionDays: steps.length
                              ? queue.retentionDays
                              : q.retentionDays,
                          },
                        }),
                      );
                      setPass("");
                      setNotice(
                        `Restored ${added.length} disabled steps. Review them in Steps.`,
                      );
                    });
                  }}
                />
              </label>
            </div>
          </>
        )}
      </fieldset>
    </section>
  );
}
