// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only

import {
  callDisposer,
  decidingLevelLabel,
  hasMajor,
  lookupHostService,
  readHostError,
  record,
  safeCount,
  type SharedCode,
} from "./host-services";

const NOTICE = "Results may be incomplete.";

/** Names this kind of search in the settings tab and the status bar. */
export const HOST_SEARCH_LABEL = "Workspace search";
export const HOST_SEARCH_TITLE = "Search notes";
export const HOST_SEARCH_NO_HOST =
  "Workspace search is not available here. You can choose another kind of search in Kwiry's settings.";
export const HOST_SEARCH_NO_MOBILE_HOST =
  "Kwiry cannot search in the mobile app yet because no sync plugin is offering search.";
export const HOST_SEARCH_NOT_OFFERED =
  "This workspace does not offer a search that Kwiry can use. You can choose another kind of search in Kwiry's settings.";
export const HOST_SEARCH_STARTING = "Search is starting…";
export const HOST_SEARCH_ACCESS_LOST = "You no longer have access to these results.";
/** A refusal before any result was shown: nothing is known to have been lost. */
export const HOST_SEARCH_NO_ACCESS = "You do not have access to search here.";
/** Also says which kind of search this is: words, looked up by the workspace, perhaps in one folder only. */
export const HOST_SEARCH_IDLE =
  "Type one or more words, then choose Search. Your workspace looks for those words in your notes, but may not search every folder.";
const HOST_SEARCH_NOTHING_HINT = "Check the spelling, or try fewer or different words.";
/** Replaces the hint above while the buttons for leaving out a word are shown. */
const HOST_SEARCH_RETRY_HINT = "Check the spelling, or leave out a word below.";
export const HOST_SEARCH_UNAVAILABLE = "Search is not available right now. Try again in a moment.";
export const HOST_SEARCH_EXPIRED = "These results expired. Search again.";
export const HOST_SEARCH_WITHDRAWN = "Search is no longer available here.";
export const HOST_RESULT_UNAVAILABLE = "That note is no longer available.";

const KNOWN_STATES = ["ready", "building", "unavailable", "not_enabled"] as const;
type KnownState = typeof KNOWN_STATES[number];

/// What a page of results amounts to. Each page covers one folder, and the host
/// does not say which others it searched or how it sorted, so this never claims
/// that everything was searched or that the best match is first. `later` marks a
/// page after the first.
export function hostSearchPageStatus(
  { rows, roomLabel, continuation }: Pick<HostSearchPage, "rows" | "roomLabel" | "continuation">,
  later: boolean,
): string {
  const folder = hasFolderName(roomLabel);
  if (rows.length > 0) {
    return `Showing ${rows.length} ${rows.length === 1 ? "result" : "results"}${folder ? " from one folder" : ""}.`;
  }
  const nothing = folder ? "No notes in this folder matched your search." : "This search found no notes.";
  if (continuation !== null) return `${nothing} Choose Next page to keep looking.`;
  if (later) return `${nothing} There are no more pages.`;
  return `${nothing} Other folders may not have been searched. ${HOST_SEARCH_NOTHING_HINT}`;
}

/// The same message, pointing to the buttons that leave out a word.
export function hostSearchRetryStatus(status: string): string {
  return status.replace(HOST_SEARCH_NOTHING_HINT, HOST_SEARCH_RETRY_HINT);
}

/// A host may name no folder, or name it with nothing readable.
export function hasFolderName(roomLabel: string | null): roomLabel is string {
  return roomLabel !== null && roomLabel.trim() !== "";
}

/** Search codes beyond the shared base, each with its family. */
export const SEARCH_CODE_FAMILIES: Readonly<Record<string, SharedCode>> = Object.freeze({
  invalid_query: "invalid_request",
  unsupported_mode: "invalid_request",
  invalid_cursor: "invalidated",
  result_unavailable: "invalidated",
});

export type HostSearchSituation = "no_host" | "without_service" | "available";

export interface HostSearchPage {
  /** Non-ready pages can also contain zero rows and no continuation. */
  ready: boolean;
  roomLabel: string | null;
  rows: { noteRef: string; path: string; title: string; excerpt: string }[];
  continuation: string | null;
  status: string;
  notice: typeof NOTICE;
}

/** One search service object, held only while a view that uses it is on screen. */
export interface HostSearchSession {
  page(query: string, signal: AbortSignal, continuation?: string): Promise<HostSearchPage>;
  /** The host resolves and opens the note; nothing here touches vault files. */
  open(ref: string, signal: AbortSignal): Promise<void>;
  /** Returns an idempotent disposer. */
  onInvalidated(listener: (reason: string | null) => void): () => void;
}

export type HostSearchLookup =
  | { readonly situation: "no_host" | "without_service" }
  | { readonly situation: "available"; readonly session: HostSearchSession };

export const hostSearchFault = {
  cancelled: () => new HostSearchFault("cancelled"),
  unavailable: () => new HostSearchFault("unavailable"),
};

class HostSearchFault extends Error {
  readonly family: SharedCode;
  constructor(readonly code: SharedCode) {
    super(code);
    this.family = code;
  }
}

/// One synchronous look on this plugin's window, not the active popout. Absence
/// and a malformed service are normal answers; nothing is cached.
export function lookupHostSearch(realm: object = window): HostSearchLookup {
  const found = lookupHostService("search", 1, realm);
  if (found.kind !== "available") return { situation: found.kind };
  const service = found.service;
  try {
    const { page, open, onInvalidated } = service;
    if (!hasMajor(service, 1) || typeof page !== "function" || typeof open !== "function"
      || typeof onInvalidated !== "function") return { situation: "without_service" };
    return {
      situation: "available",
      session: {
        async page(query, signal, continuation) {
          // This UI uses the host defaults and never selects a room, mode or page size.
          return decodePage(await Reflect.apply(page, service, [{
            query,
            ...(continuation === undefined ? {} : { cursor: continuation }),
          }, { signal }]), continuation !== undefined);
        },
        async open(ref, signal) {
          await Reflect.apply(open, service, [ref, { signal }]);
        },
        onInvalidated(listener) {
          return callDisposer(() => Reflect.apply(onInvalidated, service, [(event: unknown) => {
            let reason: unknown;
            try { reason = record(event)?.reason; } catch { reason = undefined; }
            listener(typeof reason === "string" ? reason : null);
          }]));
        },
      },
    };
  } catch {
    return { situation: "without_service" };
  }
}

export function hostSearchSituation(realm: object = window): HostSearchSituation {
  return lookupHostSearch(realm).situation;
}

export function hostSearchSituationMessage(situation: HostSearchSituation, mobileApp = false): string {
  return situation === "no_host" ? (mobileApp ? HOST_SEARCH_NO_MOBILE_HOST : HOST_SEARCH_NO_HOST)
    : situation === "without_service" ? HOST_SEARCH_NOT_OFFERED
      : HOST_SEARCH_LABEL;
}

function malformedPage(): never {
  throw hostSearchFault.unavailable();
}

/// Reads every field of the page once. Unknown states are shown as unavailable
/// with no rows; result references are kept as given (equality is not meaningful).
function decodePage(value: unknown, later: boolean): HostSearchPage {
  const page = record(value);
  if (!page) return malformedPage();
  const { room, state, items, next, notice, decidedBy } = page;
  if (notice !== NOTICE || typeof state !== "string" || !Array.isArray(items)
    || (next !== null && typeof next !== "string")) return malformedPage();
  const known = (KNOWN_STATES as readonly string[]).includes(state) ? state as KnownState : null;
  const itemCount = items.length;
  if (!safeCount(itemCount) || (known === "ready" && room === null)) return malformedPage();
  if (known !== null && known !== "ready" && itemCount > 0) return malformedPage();
  const { label: roomLabel, ref: roomRef } = record(room) ?? {};
  if (room !== null && (typeof roomLabel !== "string" || typeof roomRef !== "string")) return malformedPage();

  const rows: HostSearchPage["rows"] = [];
  if (known === "ready") {
    for (let index = 0; index < itemCount; index++) {
      const hit = record((items as unknown[])[index]);
      if (!hit) return malformedPage();
      const { ref, path, title, excerpt } = hit;
      if (typeof ref !== "string" || typeof path !== "string"
        || typeof title !== "string" || typeof excerpt !== "string") return malformedPage();
      rows.push({ noteRef: ref, path, title, excerpt });
    }
  }
  const label = typeof roomLabel === "string" ? roomLabel : null;
  const status = known === "not_enabled" ? `Search is turned off by ${decidingLevelLabel(decidedBy)}.`
    : known === "building" ? "Search is still getting ready. Try again soon."
      : known === "ready" ? hostSearchPageStatus({ rows, roomLabel: label, continuation: next }, later)
        : HOST_SEARCH_UNAVAILABLE;
  return { ready: known === "ready", roomLabel: label, rows, continuation: next, status, notice: NOTICE };
}

export interface HostSearchFailure {
  action: "access_lost" | "clear" | "discard_continuation" | "discard_result" | "keep";
  message?: string;
}

/// Maps a rejection by its code, or by its family when the code is unknown.
export function hostSearchFailure(error: unknown): HostSearchFailure {
  const failure = readHostError(error, SEARCH_CODE_FAMILIES);
  switch (failure.code) {
    case "invalid_query":
      return { action: "clear",
        message: "Use only letters, numbers and spaces, and leave out the words AND, OR and NOT." };
    case "invalid_cursor":
      return { action: "discard_continuation", message: "The next page is no longer available. Search again to see more." };
    case "result_unavailable":
      return { action: "discard_result", message: HOST_RESULT_UNAVAILABLE };
  }
  switch (failure.family) {
    case "invalid_request":
      return { action: "clear", message: "This workspace does not support that search." };
    case "access_denied":
      return { action: "access_lost", message: HOST_SEARCH_ACCESS_LOST };
    case "limited":
      return { action: "keep", message: limitMessage(failure.limit, failure.retryAfterMs) };
    case "cancelled":
    case "declined":
      return { action: "keep" };
    case "invalidated":
      return { action: "clear", message: HOST_SEARCH_EXPIRED };
    case "not_enabled":
      return { action: "clear", message: `Search is turned off by ${decidingLevelLabel(failure.decidedBy)}.` };
    case "conflict":
      return { action: "clear", message: "Something changed during the search. Search again." };
    case "read_only":
      return { action: "clear", message: "This workspace is read-only right now." };
    case "unavailable":
      return { action: "clear", message: HOST_SEARCH_UNAVAILABLE };
  }
}

/// Fixed wording for an invalidation, by reason. Unknown reasons are a full invalidation.
export function hostInvalidationMessage(reason: string | null): { message: string; detach: boolean } {
  switch (reason) {
    case "access":
      return { message: HOST_SEARCH_ACCESS_LOST, detach: false };
    case "workspace":
      return { message: "The workspace changed. Search again.", detach: false };
    case "lifecycle":
      return { message: HOST_SEARCH_EXPIRED, detach: false };
    case "withdrawn":
      return { message: HOST_SEARCH_WITHDRAWN, detach: true };
    default:
      return { message: HOST_SEARCH_EXPIRED, detach: true };
  }
}

const LIMIT_SENTENCES: Readonly<Record<string, string>> = {
  requestBytes: "Your search is too long.",
  queryBytes: "Your search is too long.",
  queryTerms: "Your search has too many words.",
  requests: "There have been too many searches in a short time.",
  concurrency: "Too many searches are running at once.",
  concurrentSearches: "Too many searches are running at once.",
  globalConcurrentSearches: "Too many people are searching at once.",
  dailyOperations: "Today's search limit has been reached.",
  dailyBytes: "Today's search limit has been reached.",
  deadlineMs: "The search took too long.",
};

function limitMessage(
  limit: { dimension: string | null; maximum: number | null; origin: unknown } | null,
  retryAfterMs: number | null,
): string {
  const dimension = limit?.dimension ?? "";
  let message = Object.hasOwn(LIMIT_SENTENCES, dimension) ? LIMIT_SENTENCES[dimension] ?? "" : "Search has reached a limit.";
  // The number of words is the only maximum a person can act on.
  if (dimension === "queryTerms" && limit?.maximum != null) message += ` Use at most ${limit.maximum}.`;
  if (limit) message += ` This limit is set by ${decidingLevelLabel(limit.origin)}.`;
  if (retryAfterMs !== null) message += ` Try again in ${waitText(retryAfterMs)}.`;
  return message;
}

function waitText(ms: number): string {
  const seconds = Math.max(1, Math.ceil(ms / 1_000));
  const [count, unit] = seconds < 120 ? [seconds, "second"]
    : seconds < 7_200 ? [Math.ceil(seconds / 60), "minute"]
      : [Math.ceil(seconds / 3_600), "hour"];
  return `${count} ${unit}${count === 1 ? "" : "s"}`;
}
