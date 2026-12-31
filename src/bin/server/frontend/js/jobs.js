// @ts-check
import { api, del } from "./api.js";
import { plural } from "./artist.js";
import { viewEntry } from "./entry-view.js";
import { LibraryChanges } from "./library-changes.js";
import { LiveEvents } from "./live.js";
import { el } from "./util.js";

// ---------- jobs: every server job, live — GET /api/jobs and the
// /api/jobs/events SSE feed (see jobs_api.rs) ----------
//
// The one record of what the server is doing or has done: imports from
// this page or anywhere else, library updates, the source finder's attach
// jobs, NRS's store-protocol ingests. Running jobs arrive over the event
// feed (a snapshot first, then each change, at most about once a second
// per job); finished ones come from the server's history, newest first, a
// page at a time. The Jobs mode shows all of it; the import page shows its
// own kinds through `recent` and `renderCard`.
export const Jobs = (() => {
  const viewEl = document.getElementById("view-jobs");
  const badgeEls = document.querySelectorAll(".jobs-badge");
  const HISTORY_PAGE = 25;

  const running = new Map(); // job_id -> JobView
  let finished = []; // JobView, newest first
  let historyLoaded = false;
  let moreHistory = true;
  let historyQuery = "";
  let historyTimer;
  let loadingHistory = false;
  let historyError = null;
  let connected = false;
  const canceling = new Set();
  const expanded = new Set();
  const listeners = new Set();
  let renderQueued = false;

  const isRunningView = (v) => v.status === "pending" || v.status === "running";
  const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

  // A JobView in the shape the job card renders.
  function toCard(v) {
    return {
      id: v.job_id,
      kind: v.op,
      query: v.label || v.op,
      status: v.status,
      stage: v.progress?.stage || null,
      message: v.progress?.message || null,
      detail: v.progress?.detail || null,
      entryId: v.result?.entry_id ?? null,
      result: v.result || null,
      errorMessage: v.error?.message || null,
      createdAt: v.created_at,
      updatedAt: v.updated_at,
      canceling: canceling.has(v.job_id),
    };
  }

  function updateSummary(r) {
    if (!r) return "done";
    const all = r.roots || [];
    const failed = all.filter((x) => x.error).length;
    const newItems = Object.values(r.listings || {}).reduce((n, k) => n + (k.new_items || 0), 0);
    const parts = [plural(all.length, "root")];
    if (failed) parts.push(`${failed} failed`);
    parts.push(plural(newItems, "new listing item"));
    parts.push(
      plural(r.youtube_units ?? 0, "YouTube unit") +
        (r.youtube_units_today != null ? ` (${r.youtube_units_today} today)` : "")
    );
    const promoted = r.promoted;
    if (promoted && promoted.selected) {
      parts.push(`${plural(promoted.promoted, "name-only song")} given full info`);
      if (promoted.failed) parts.push(`${promoted.failed} failed`);
    }
    for (const note of promoted?.notes || []) parts.push(note);
    for (const note of r.description_credits?.notes || []) parts.push(`description credits: ${note}`);
    if (r.mirror && r.mirror.to !== r.mirror.from) {
      parts.push(`MusicBrainz mirror ${r.mirror.from} → ${r.mirror.to}`);
    }
    return parts.join(" · ");
  }

  const RUNNING = (job) => job.status === "pending" || job.status === "running";
  const FAILED = (job) => ["failed", "canceled", "interrupted"].includes(job.status);

  // Renders `job.detail` (see `ingest_progress::JobProgressSink` on the
  // server) as a CLI-import-style panel: fetched/failed counters, the
  // handful of most recent per-pair fetch lines, and live per-domain HTTP
  // in-flight/done counts — everything the `import` binary's terminal
  // shows, minus the log-level-gated debug lines. Returns `null` while a
  // job hasn't reported a detail payload yet (still `pending`, or a job
  // kind that never sends one).
  // The specific failures, not just a count — collapsed by default since
  // there can be up to 100 of them (see `MAX_FAILURES` server-side), but
  // present and searchable instead of scrolling out of a 6-line rolling
  // log the moment the next successful fetch comes in. This is the record
  // that was missing when a big `@ShirakamiFubuki` import had ~180
  // failures no one could identify afterwards.
  function renderFailures(detail) {
    const failures = detail.failures;
    if (!Array.isArray(failures) || !failures.length) return null;
    const truncated = detail.entries_failed > failures.length;
    const label =
      `${detail.entries_failed} failed request${detail.entries_failed === 1 ? "" : "s"}` +
      (truncated ? ` (first ${failures.length} shown)` : "");
    return el("details", { className: "ingest-job-failures mt-0 mr-0 mb-1 ml-0 font-sans text-[10.5px]" }, [
      el("summary", { text: label }),
      el(
        "ul",
        { className: "ingest-job-failures-list list-none mt-1 mr-0 mb-0 ml-0 p-0 max-h-[160px] overflow-y-auto leading-[1.5] text-base-content/68 [&_li]:[overflow-wrap:anywhere] [&_li]:whitespace-pre-wrap [&_li]:border-t [&_li]:border-t-base-300 [&_li]:py-0.5 [&_li]:px-0 [&_li:first-child]:border-t-0" },
        failures.map((line) => el("li", { text: line }))
      ),
    ]);
  }

  function renderActivity(detail, { compact = false } = {}) {
    if (!detail) return null;

    const counters = el("p", { className: "ingest-job-counters mt-0 mr-0 mb-1 ml-0 flex gap-2.5 font-sans text-[11px] text-base-content/68" }, [
      el("span", { text: `${detail.entries_fetched ?? 0} fetched` }),
      detail.entries_failed
        ? el("span", { className: "ingest-job-counter-failed text-error", text: `${detail.entries_failed} failed` })
        : null,
      detail.youtube_quota_units
        ? el("span", {
            text: `${detail.youtube_quota_units} YouTube quota unit${detail.youtube_quota_units === 1 ? "" : "s"}`,
          })
        : null,
    ]);
    const failures = renderFailures(detail);

    // Once a job is done, the live fetch log and per-domain in-flight
    // counts are just noise (frozen at whatever they were mid-flight) —
    // the running totals are what's worth keeping around. Failed/canceled
    // jobs are the exception: what was happening right before it stopped
    // is exactly the forensic detail worth keeping visible. The failure
    // list itself is worth keeping in every case, compact included — it's
    // the one thing here that isn't just a snapshot of transient activity.
    if (compact) {
      return el("div", { className: "ingest-job-activity mt-1 py-1.5 px-2 bg-base-200 border border-base-300" }, [counters, failures]);
    }

    const recent = Array.isArray(detail.recent) && detail.recent.length
      ? el(
          "ul",
          { className: "ingest-job-log list-none mt-0 mr-0 mb-1 ml-0 p-0 max-h-24 overflow-y-auto font-sans text-[10.5px] leading-[1.5] text-base-content/48 [&_li]:[overflow-wrap:anywhere] [&_li]:whitespace-pre-wrap [&_li:last-child]:text-base-content/68" },
          detail.recent.slice(-6).map((line) => el("li", { text: line }))
        )
      : null;

    const domains = Array.isArray(detail.http) && detail.http.length
      ? el(
          "ul",
          { className: "ingest-job-domains list-none m-0 p-0 flex flex-wrap gap-y-1 gap-x-2.5 font-sans text-[10.5px] [&_li]:flex [&_li]:gap-[5px] [&_li]:text-base-content/48" },
          detail.http.slice(0, 6).map((d) =>
            el("li", { className: d.in_flight ? "active" : "" }, [
              el("span", { className: "ingest-job-domain-host [overflow-wrap:anywhere]", text: d.host }),
              el("span", {
                className: "ingest-job-domain-count",
                text: d.in_flight ? `${d.in_flight} in flight · ${d.done} done` : `${d.done} done`,
              }),
            ])
          )
        )
      : null;

    return el("div", { className: "ingest-job-activity mt-1 py-1.5 px-2 bg-base-200 border border-base-300" }, [counters, failures, recent, domains]);
  }

  function renderJob(job, { onDismiss } = {}) {
    let statusEl;
    if (job.status === "succeeded" && job.kind === "update" && (job.result?.roots || []).some((r) => r.error)) {
      statusEl = el("span", { className: "ingest-job-status error flex-none w-3.5 h-3.5 mt-px flex items-center justify-center [&.done]:text-secondary [&.error]:text-error", text: "!", title: "Some roots failed" });
    } else if (job.status === "succeeded") {
      statusEl = el("span", { className: "ingest-job-status done flex-none w-3.5 h-3.5 mt-px flex items-center justify-center [&.done]:text-secondary [&.error]:text-error", text: "✓" });
    } else if (FAILED(job)) {
      statusEl = el("span", { className: "ingest-job-status error flex-none w-3.5 h-3.5 mt-px flex items-center justify-center [&.done]:text-secondary [&.error]:text-error", text: "✕" });
    } else {
      statusEl = el("span", { className: "ingest-job-status flex-none w-3.5 h-3.5 mt-px flex items-center justify-center [&.done]:text-secondary [&.error]:text-error" }, [
        el("span", { className: "ingest-job-spinner w-2.5 h-2.5 rounded-[50%] border-[2px] border-base-300 [border-top-color:var(--brass)] [animation:ingest-spin_800ms_linear_infinite] motion-reduce:[animation:none]" }),
      ]);
    }

    const body = el("div", { className: "ingest-job-body flex-1 min-w-0" }, [
      el("p", { className: "ingest-job-query [overflow-wrap:anywhere] text-base-content/68 text-[12px] [.import-jobs_&]:text-[13px]", text: job.query }),
    ]);

    if (job.status === "succeeded" && job.kind === "update") {
      body.appendChild(el("p", { className: "ingest-job-detail mt-0.5 mr-0 mb-0 ml-0 font-sans text-[11px] text-base-content/68 [&.error]:text-error [.import-jobs_&]:text-[12px]", text: updateSummary(job.result) }));
      const failed = (job.result?.roots || []).filter((r) => r.error);
      if (failed.length) {
        body.appendChild(
          el("details", { className: "ingest-job-failures mt-0 mr-0 mb-1 ml-0 font-sans text-[10.5px]" }, [
            el("summary", { text: `${failed.length} root${failed.length === 1 ? "" : "s"} failed` }),
            el(
              "ul",
              { className: "ingest-job-failures-list list-none mt-1 mr-0 mb-0 ml-0 p-0 max-h-[160px] overflow-y-auto leading-[1.5] text-base-content/68 [&_li]:[overflow-wrap:anywhere] [&_li]:whitespace-pre-wrap [&_li]:border-t [&_li]:border-t-base-300 [&_li]:py-0.5 [&_li]:px-0 [&_li:first-child]:border-t-0" },
              failed.map((r) => el("li", { text: `${r.url}: ${r.error}` }))
            ),
          ])
        );
      }
    } else if (job.status === "succeeded") {
      body.appendChild(
        el("button", {
          className: "ingest-job-link inline-block mt-0.5 border-0 bg-none p-0 [font:inherit] text-[12px] text-secondary no-underline cursor-pointer hover:underline [.import-jobs_&]:text-[12px]",
          type: "button",
          text: "Open →",
          onclick: () => viewEntry(job.entryId),
        })
      );
      const summary = renderActivity(job.detail, { compact: true });
      if (summary) body.appendChild(summary);
    } else if (FAILED(job)) {
      body.appendChild(
        el("p", {
          className: "ingest-job-detail error mt-0.5 mr-0 mb-0 ml-0 font-sans text-[11px] text-base-content/68 [&.error]:text-error [.import-jobs_&]:text-[12px]",
          text: job.errorMessage || (job.status === "interrupted" ? "cut off by a server restart" : job.status),
        })
      );
      // A canceled/failed job can still carry a `detail` snapshot from its
      // last tick before it stopped — worth keeping visible as a record of
      // how far it got, not just clearing it.
      const activity = renderActivity(job.detail);
      if (activity) body.appendChild(activity);
    } else {
      body.appendChild(
        el("p", { className: "ingest-job-detail mt-0.5 mr-0 mb-0 ml-0 font-sans text-[11px] text-base-content/68 [&.error]:text-error [.import-jobs_&]:text-[12px]", text: job.message || job.stage || "queued…" })
      );
      const activity = renderActivity(job.detail);
      if (activity) body.appendChild(activity);
    }

    const actions = [];
    if (RUNNING(job)) {
      actions.push(
        el("button", {
          className: "ingest-job-cancel flex-none border border-base-300 bg-none text-base-content/68 cursor-pointer text-[11px] py-[3px] px-2 leading-[1] self-start [&:hover:not(:disabled)]:border-error [&:hover:not(:disabled)]:text-error disabled:opacity-60 disabled:cursor-default",
          type: "button",
          text: job.canceling ? "Canceling…" : "Cancel",
          disabled: job.canceling,
          onclick: () => cancel(job.id),
        })
      );
    }
    if (job.detail) {
      actions.push(
        el("button", {
          className: "ingest-job-download flex-none border border-base-300 bg-none text-base-content/68 cursor-pointer text-[11px] py-[3px] px-2 leading-[1] self-start hover:border-primary hover:text-primary",
          type: "button",
          title: "Download this job's log as a text file",
          text: "Log",
          onclick: () => downloadJobLog(job),
        })
      );
    }
    if (onDismiss) {
      actions.push(
        el("button", {
          className: "ingest-job-dismiss flex-none border-0 bg-none text-base-content/48 cursor-pointer text-[13px] py-0 px-0.5 leading-[1] hover:text-base-content",
          type: "button",
          "aria-label": "Dismiss",
          text: "×",
          onclick: onDismiss,
        })
      );
    }

    return el("li", { className: "ingest-job flex items-start gap-2 py-[7px] px-0 border-t border-t-base-300 [.import-jobs_&]:py-2.5 [.import-jobs_&]:px-0" }, [statusEl, body, ...actions]);
  }

  // Plain-text rendering of everything a job's card knows, for people who'd
  // rather read the outcome in a text editor / paste it somewhere than dig
  // through the server's own log output (which needs shell access, and
  // only has whatever the process's stdout was redirected to) or click
  // open the collapsed failures list. This is the entire point of keeping
  // `detail.failures` around uncapped-in-spirit (well, capped at 100, but
  // far more than the 6-line activity log shows) — it's finally readable.
  function jobLogText(job) {
    const lines = [];
    lines.push(`musiclib-rs job log`);
    lines.push(`job: ${job.query}`);
    lines.push(`kind: ${job.kind}`);
    lines.push(`job id: ${job.id}`);
    lines.push(`status: ${job.status}`);
    if (job.createdAt) lines.push(`started: ${job.createdAt}`);
    if (job.updatedAt) lines.push(`last update: ${job.updatedAt}`);
    if (job.status === "succeeded") lines.push(`entry id: ${job.entryId}`);
    if (job.errorMessage) lines.push(`error: ${job.errorMessage}`);
    lines.push("");

    const d = job.detail;
    if (!d) {
      lines.push("(no progress was reported for this job)");
      return lines.join("\n");
    }

    lines.push(
      `summary: ${d.entries_fetched ?? 0} fetched, ${d.entries_failed ?? 0} failed` +
        (d.youtube_quota_units ? `, ${d.youtube_quota_units} YouTube quota unit(s)` : "")
    );
    lines.push("");

    lines.push(`failed requests (${d.entries_failed ?? 0}):`);
    if (Array.isArray(d.failures) && d.failures.length) {
      if (d.entries_failed > d.failures.length) {
        lines.push(`  (showing the first ${d.failures.length})`);
      }
      for (const f of d.failures) lines.push(`  ${f}`);
    } else {
      lines.push("  (none)");
    }
    lines.push("");

    if (Array.isArray(d.recent) && d.recent.length) {
      lines.push("most recent activity:");
      for (const r of d.recent) lines.push(`  ${r}`);
      lines.push("");
    }

    if (Array.isArray(d.http) && d.http.length) {
      lines.push("HTTP activity by domain:");
      for (const h of d.http) {
        lines.push(
          `  ${h.host}: ${h.in_flight ? `${h.in_flight} in flight, ` : ""}${h.done} done`
        );
      }
    }

    return lines.join("\n");
  }

  function downloadJobLog(job) {
    const blob = new Blob([jobLogText(job)], { type: "text/plain" });
    const url = URL.createObjectURL(blob);
    const a = el("a", { href: url, download: `musiclib-job-${job.id}.log.txt` });
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  }

  function renderCard(view, opts) {
    return renderJob(toCard(view), opts);
  }

  function upsert(view) {
    const id = view.job_id;
    if (isRunningView(view)) {
      running.set(id, view);
      return;
    }
    const wasRunning = running.delete(id);
    canceling.delete(id);
    finished = [view, ...finished.filter((f) => f.job_id !== id)];
    if (wasRunning && view.op === "update" && view.status === "succeeded") LibraryChanges.changed();
  }

  function changed(view) {
    const n = running.size;
    for (const badgeEl of badgeEls) {
      badgeEl.hidden = n === 0;
      badgeEl.textContent = n ? String(n) : "";
      badgeEl.title = n ? `${plural(n, "job")} running` : "";
    }
    for (const fn of listeners) fn(view || null);
    if (!viewEl.hidden && !renderQueued) {
      renderQueued = true;
      requestAnimationFrame(() => {
        renderQueued = false;
        render();
      });
    }
  }

  function connect() {
    LiveEvents.open("/api/jobs/events", {
      onopen: () => {
        connected = true;
        changed(null);
      },
      onerror: () => {
        connected = false;
        changed(null);
      },
      onmessage,
    });
  }

  function onmessage(e) {
  let msg;
  try {
    msg = JSON.parse(e.data);
  } catch {
    return;
  }
  if (msg.type === "snapshot") {
    // Jobs that ended while the feed was down: their final state is
    // in history.
    const gone = [...running.keys()].filter((id) => !msg.running.some((v) => v.job_id === id));
    running.clear();
    for (const v of msg.running) running.set(v.job_id, v);
    if (gone.length) loadHistory(false);
    changed(null);
  } else if (msg.type === "job") {
    upsert(msg.job);
    changed(msg.job);
  }
  }

  // The first page of history, or (`more`) the page after what's loaded.
  async function loadHistory(more) {
    if (loadingHistory) return;
    loadingHistory = true;
    const last = finished[finished.length - 1];
    const before = more && last ? `&before=${Math.floor(Date.parse(last.created_at) / 1000)}` : "";
    try {
      const q = historyQuery ? `&q=${encodeURIComponent(historyQuery)}` : "";
      const data = await api(`/api/jobs?limit=${HISTORY_PAGE}${before}${q}`);
      const page = data.finished || [];
      if (more) {
        const have = new Set(finished.map((f) => f.job_id));
        finished = [...finished, ...page.filter((v) => !have.has(v.job_id))];
      } else {
        // Keep any job the feed finished meanwhile that the page predates.
        const inPage = new Set(page.map((v) => v.job_id));
        const newer = finished.filter((f) => !inPage.has(f.job_id) && (!page[0] || f.created_at >= page[0].created_at));
        finished = [...newer, ...page];
      }
      moreHistory = page.length === HISTORY_PAGE;
      historyLoaded = true;
      historyError = null;
    } catch (e) {
      historyError = e.message;
    }
    loadingHistory = false;
    changed(null);
  }

  function searchHistory(q) {
    historyQuery = q.trim();
    clearTimeout(historyTimer);
    historyTimer = setTimeout(() => {
      finished = [];
      moreHistory = true;
      historyLoaded = false;
      loadHistory(false);
    }, 250);
  }

  async function cancel(id) {
    if (canceling.has(id)) return;
    canceling.add(id);
    changed(null);
    try {
      await del(`/api/jobs/${id}`);
    } catch (e) {
      canceling.delete(id);
      historyError = e.message;
      changed(null);
    }
  }

  // The newest `n` jobs of the kinds `ops`, running ones first.
  function recent(ops, n) {
    const mine = (v) => ops.includes(v.op);
    const live = [...running.values()].filter(mine).reverse();
    return [...live, ...finished.filter(mine)].slice(0, n);
  }

  const isUpdating = () => [...running.values()].some((v) => v.op === "update");

  function subscribe(fn) {
    listeners.add(fn);
  }

  const OP_LABEL = { ingest: "Import", update: "Update", attach_source: "Attach source", full_info: "Full info" };
  const TRIGGER_LABEL = { manual: "", schedule: "scheduled", store_protocol: "from NRS" };

  function duration(v) {
    const start = Date.parse(v.started_at || v.created_at);
    const end = v.finished_at ? Date.parse(v.finished_at) : Date.now();
    if (!Number.isFinite(start) || !Number.isFinite(end)) return "";
    const s = Math.max(0, Math.round((end - start) / 1000));
    if (s < 60) return `${s}s`;
    if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
    return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  }

  function summary(v) {
    if (v.error?.message) return v.error.message;
    if (v.status === "interrupted") return "cut off by a server restart";
    if (v.status === "canceled") return "canceled";
    if (v.op === "update" && v.result) return updateSummary(v.result);
    const d = v.progress?.detail;
    if (d && d.entries_fetched != null) {
      return `${d.entries_fetched} fetched` + (d.entries_failed ? ` · ${d.entries_failed} failed` : "");
    }
    return v.progress?.message || "";
  }

  function statusMark(v) {
    if (v.status === "succeeded") {
      const partial = v.op === "update" && (v.result?.roots || []).some((r) => r.error);
      return el("span", {
        className: `job-mark ${partial ? "error" : "done"} flex-none w-[1.2em] font-sans text-[13px] [&.done]:text-secondary [&.error]:text-error`,
        text: partial ? "!" : "✓",
        title: partial ? "Some roots failed" : "Succeeded",
      });
    }
    return el("span", { className: "job-mark error flex-none w-[1.2em] font-sans text-[13px] [&.done]:text-secondary [&.error]:text-error", text: "✕", title: v.status });
  }

  function renderHistoryRow(v) {
    const open = expanded.has(v.job_id);
    const when = new Date(v.created_at).toLocaleString();
    const tags = [OP_LABEL[v.op] || v.op, TRIGGER_LABEL[v.trigger] || ""].filter(Boolean).join(" · ");
    const row = el(
      "button",
      {
        className: "job-row flex gap-2.5 items-baseline w-full py-2 px-0 border-0 bg-none text-inherit text-left cursor-pointer",
        type: "button",
        "aria-expanded": open,
        onclick: () => {
          if (open) expanded.delete(v.job_id);
          else expanded.add(v.job_id);
          render();
        },
      },
      [
        statusMark(v),
        el("span", { className: "job-row-main flex-1 min-w-0 flex flex-col gap-px" }, [
          el("span", { className: "job-row-label [.job-row:hover_&]:text-primary text-[14px] [overflow-wrap:anywhere] [display:-webkit-box] [-webkit-line-clamp:1] [-webkit-box-orient:vertical] overflow-hidden", text: v.label || v.op }),
          el("span", { className: "job-row-meta font-sans text-[11px] text-base-content/68 [overflow-wrap:anywhere]", text: `${tags} · ${when} · ${duration(v)}` }),
          el("span", { className: "job-row-summary font-sans text-[11px] text-base-content/68 [overflow-wrap:anywhere] [display:-webkit-box] [-webkit-line-clamp:2] [-webkit-box-orient:vertical] overflow-hidden", text: summary(v) }),
        ]),
      ]
    );
    return el("li", { className: "job-history-item border-t border-t-base-300 first:border-t-0" }, [
      row,
      open ? el("ul", { className: "ingest-jobs list-none mt-2.5 mr-0 mb-0 ml-0 p-0 [.job-history-item_&]:mt-1.5" }, [renderCard(v)]) : null,
    ]);
  }

  function render() {
    const focused = document.activeElement?.id === "job-history-search";
    viewEl.innerHTML = "";
    queueMicrotask(() => {
      if (!focused) return;
      const input = document.getElementById("job-history-search");
      input?.focus();
      input?.setSelectionRange(input.value.length, input.value.length);
    });
    const live = [...running.values()];
    viewEl.appendChild(
      el("div", { className: "import-view jobs-view" }, [
        el("h2", { className: "section-title font-(family-name:--font-display) text-[22px] font-bold tracking-[-.02em] leading-[1.15] mt-0 mr-0 mb-2 ml-0", text: "Activity" }),
        el("p", {
          className: "card-meta text-base-content/68 mt-0 mr-0 mb-5 ml-0 text-[13.5px] leading-[1.5]",
          text: connected
            ? "Imports, library updates and source attaches, started from any tab, by NRS or by the scheduler. Updated live."
            : "Connecting to the server…",
        }),
        el("p", { className: "manifest-label [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold", text: live.length ? `Running · ${live.length}` : "Nothing running" }),
        live.length ? el("ul", { className: "ingest-jobs list-none mt-2.5 mr-0 mb-0 ml-0 p-0 [.job-history-item_&]:mt-1.5" }, live.map((v) => renderCard(v))) : null,
        el("p", { className: "manifest-label [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold", text: "Scheduled" }),
        el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: "No scheduled jobs yet." }),
        el("p", {
          className: "manifest-label [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold",
          text: historyLoaded && !finished.length ? (historyQuery ? `No jobs match "${historyQuery}"` : "No finished jobs yet") : "History",
        }),
        el("input", {
          id: "job-history-search",
          className: "list-search",
          type: "search",
          placeholder: "Search history by title, kind or error",
          "aria-label": "Search job history",
          value: historyQuery,
          oninput: (e) => searchHistory(e.target.value),
        }),
        historyError ? el("p", { className: "rail-foot-error mt-2 mr-0 mb-0 ml-0 text-error text-[12px]", text: historyError }) : null,
        finished.length ? el("ul", { className: "job-history list-none mt-0 mr-0 mb-3 ml-0 p-0" }, finished.map(renderHistoryRow)) : null,
        historyLoaded && moreHistory
          ? el("button", {
              className: "btn btn-sm",
              type: "button",
              text: loadingHistory ? "Loading…" : "Load older",
              disabled: loadingHistory,
              onclick: () => loadHistory(true),
            })
          : null,
      ])
    );
  }

  function init() {
    connect();
    loadHistory(false);
  }

  return { init, render, renderCard, recent, isUpdating, subscribe, cancel };
})();
