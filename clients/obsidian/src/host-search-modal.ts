// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only

import { Modal, type App } from "obsidian";

import type { HostSearchAccess } from "./backends/host-search-backend";
import { markTypedWords } from "./excerpt";
import {
  HOST_SEARCH_IDLE,
  HOST_SEARCH_NO_ACCESS,
  HOST_SEARCH_TITLE,
  hasFolderName,
  hostInvalidationMessage,
  hostSearchFailure,
  hostSearchPageStatus,
  hostSearchRetryStatus,
  hostSearchSituationMessage,
  type HostSearchFailure,
  type HostSearchPage,
  type HostSearchSession,
} from "./host-search";
import { LatestRequestEpoch } from "./latest-request-epoch";

export class HostSearchModal extends Modal {
  private readonly interaction = new LatestRequestEpoch();
  /// Counts user actions only (typing, Search, Next, a result click, closing).
  /// An invalidation supersedes the interaction but is not a user action.
  private userActions = 0;
  private operation: AbortController | null = null;
  private activeQuery: string | null = null;
  private displayed: HostSearchPage | null = null;
  /** Whether this dialog has shown any result, which decides how a refusal is worded. */
  private resultsShown = false;
  private renderRevision = 0;
  /** The result or retry buttons on screen, in order, for the arrow keys. */
  private pageButtons: HTMLElement[] = [];
  private view: ReturnType<HostSearchModal["createView"]> | null = null;
  private session: HostSearchSession | null = null;
  private stopInvalidation: (() => void) | null = null;

  constructor(
    app: App,
    private readonly host: HostSearchAccess,
    private readonly onClosed: () => void,
    /** The Obsidian mobile app, not a phone's browser: only the app reports its keyboard and safe areas. */
    private readonly mobileApp = false,
  ) {
    super(app);
  }

  onOpen(): void {
    this.setTitle(HOST_SEARCH_TITLE);
    this.contentEl.addClass("kwiry-host-search");
    this.modalEl.addClass("kwiry-host-search-modal");
    if (this.mobileApp) this.modalEl.addClass("kwiry-mobile-app");
    const view = this.view = this.createView();
    const { form, input, status, next } = view;
    // The invalidation listener is registered here, before the first page.
    const unavailable = this.attach();
    status.textContent = unavailable ?? HOST_SEARCH_IDLE;
    this.draw(null);
    input.addEventListener("input", () => {
      this.userActions += 1;
      this.cancel();
      this.activeQuery = null;
      this.draw(null);
      status.textContent = this.session ? HOST_SEARCH_IDLE : status.textContent;
      view.pageControls.disabled = false;
    });
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      this.userActions += 1;
      if (!this.view) return;
      this.draw(null);
      // A provider may have arrived, or a withdrawn one returned: look again.
      const missing = this.attach();
      if (missing !== null) {
        this.setStatus(missing);
        return;
      }
      status.textContent = HOST_SEARCH_IDLE;
      // Phone keyboards add a space after a suggested word, and the host refuses
      // a query that ends with one. An empty field is not worth a call.
      const query = input.value.trim();
      if (query === "") return;
      this.activeQuery = query;
      // Put an on-screen keyboard away so the results have the screen.
      if (this.mobileApp || window.matchMedia("(pointer: coarse)").matches) input.blur();
      void this.requestPage(this.activeQuery);
    });
    next.addEventListener("click", () => {
      this.userActions += 1;
      const continuation = this.displayed?.continuation;
      if (!this.operation && this.activeQuery !== null && typeof continuation === "string") {
        void this.requestPage(this.activeQuery, continuation);
      }
    });
    this.contentEl.addEventListener("keydown", (event) => this.moveFocus(event));
    input.focus();
  }

  onClose(): void {
    this.userActions += 1;
    this.clearInteraction();
    this.detach();
    this.view = null;
    this.contentEl.empty();
    this.onClosed();
  }

  /// A provider arrived while this view was open without one: take it up now,
  /// so the person is not left reading an outdated message.
  providerArrived(): void {
    if (this.view && !this.session) this.setStatus(this.attach() ?? HOST_SEARCH_IDLE);
  }

  /// Holds the service object while this view is on screen. Returns the
  /// message to show when no service is offered.
  private attach(): string | null {
    if (this.session) return null;
    const found = this.host.lookup();
    if (found.situation !== "available") return hostSearchSituationMessage(found.situation, this.mobileApp);
    const session = found.session;
    this.session = session;
    this.stopInvalidation = session.onInvalidated((reason) => {
      if (this.session !== session) return;
      const { message, detach } = hostInvalidationMessage(reason);
      this.clearInteraction();
      if (detach) this.detach();
      // A host may announce lost access just before it refuses a first search.
      this.setStatus(reason === "access" && !this.resultsShown ? HOST_SEARCH_NO_ACCESS : message, true);
    });
    return null;
  }

  private detach(): void {
    const stop = this.stopInvalidation;
    this.stopInvalidation = null;
    this.session = null;
    stop?.();
  }

  private clearInteraction(): void {
    this.activeQuery = null;
    this.draw(null);
    if (this.view) {
      this.view.input.value = "";
      this.view.pageControls.disabled = false;
    }
    this.cancel();
  }

  private createView() {
    const form = this.contentEl.createEl("form", { cls: "kwiry-host-search-form" });
    const input = form.createEl("input", { type: "text", placeholder: "Words to look for", attr: {
      "aria-label": "Words to look for", autocomplete: "off", autocapitalize: "off", spellcheck: "false",
      enterkeyhint: "search",
    } });
    const submit = form.createEl("button", { cls: "mod-cta", text: "Search", attr: { type: "submit" } });
    const summary = this.contentEl.createDiv({ cls: "kwiry-host-search-summary" });
    const status = summary.createEl("p", { attr: { role: "status", tabindex: "-1" } });
    const notice = summary.createEl("p", { attr: { role: "status" } });
    const pageControls = this.contentEl.createEl("fieldset", { cls: "kwiry-host-search-page" });
    // Every element holding service-supplied text isolates its direction, so
    // embedded bidirectional controls cannot reorder the text around it.
    const room = pageControls.createEl("h3");
    const retry = pageControls.createDiv({ cls: "kwiry-host-search-retry" });
    const results = pageControls.createEl("ul", { cls: "kwiry-host-search-results" });
    const next = pageControls.createEl("button", { text: "Next page", attr: { type: "button" } });
    next.hidden = true;
    return { form, input, submit, status, notice, pageControls, room, retry, results, next };
  }

  private draw(page: HostSearchPage | null): void {
    this.displayed = page;
    const revision = ++this.renderRevision;
    if (!this.view) return;
    const { notice, room, retry, results, next } = this.view;
    notice.textContent = page?.notice ?? "";
    // The folder is named on an empty page too: that is where nothing was found.
    const folder = page?.roomLabel ?? null;
    room.empty();
    room.hidden = !hasFolderName(folder);
    if (hasFolderName(folder)) {
      room.appendText("Folder: ");
      room.createEl("bdi", { text: folder, attr: { dir: "auto" } });
    }
    retry.empty();
    retry.hidden = true;
    results.empty();
    this.pageButtons = [];
    next.hidden = page === null || page.continuation === null;
    if (!page) return;
    if (page.rows.length > 0) this.resultsShown = true;
    for (const [index, row] of page.rows.entries()) {
      const item = results.createEl("li");
      const button = item.createEl("button", { text: row.title, attr: { type: "button", dir: "auto" } });
      item.createDiv({ cls: "kwiry-host-search-path", text: row.path, attr: { dir: "auto" } });
      if (row.excerpt) {
        const excerpt = item.createDiv({ cls: "kwiry-result-excerpt", attr: { dir: "auto" } });
        for (const { text, highlighted } of markTypedWords(row.excerpt, this.activeQuery ?? "")) {
          if (highlighted) excerpt.createEl("mark", { text });
          else excerpt.appendText(text);
        }
      }
      this.pageButtons.push(button);
      button.addEventListener("click", () => {
        if (!this.operation && this.renderRevision === revision) void this.openRow(index);
      });
    }
  }

  /** Returns whether any word was offered. */
  private offerRetry(query: string): boolean {
    if (!this.view) return false;
    const { form, input, status, retry } = this.view;
    const revision = this.renderRevision;
    // Compare without case, but display and resubmit the original spelling.
    const words = query.split(/\s+/u);
    const key = (word: string) => word.normalize().toLowerCase();
    const choices = new Map<string, string>();
    for (const word of words) {
      const id = key(word);
      if (!choices.has(id)) choices.set(id, word);
      if (choices.size === 8) break;
    }
    if (choices.size < 2) return false;
    retry.hidden = false;
    retry.createEl("p", { text: "Try again without:" });
    for (const [id, word] of choices) {
      const button = retry.createEl("button", { attr: { type: "button", "aria-label": `Search again without ${word}` } });
      button.createEl("bdi", { text: word, attr: { dir: "auto" } });
      this.pageButtons.push(button);
      button.addEventListener("click", () => {
        if (this.operation || this.renderRevision !== revision) return;
        input.value = words.filter((part) => key(part) !== id).join(" ");
        form.requestSubmit();
        // The pressed button is gone. Keep focus in the dialog without raising the keyboard.
        status.focus();
      });
    }
    return true;
  }

  /// Up and Down move between the field, the page buttons and Next page. Enter then
  /// acts on whichever has the focus, and Tab still visits everything.
  private moveFocus(event: KeyboardEvent): void {
    const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
    if (!this.view || step === 0 || event.isComposing
      || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const { input, next, pageControls } = this.view;
    if (pageControls.disabled) return;
    const stops = [input, ...this.pageButtons, ...(next.hidden ? [] : [next])];
    const at = stops.indexOf(event.target as HTMLElement);
    // From anywhere else, such as the message line, Down enters the results and Up returns to the field.
    const target = stops[at < 0 ? Math.max(step, 0) : at + step];
    if (!target) return;
    event.preventDefault();
    target.focus();
  }

  private async requestPage(query: string, continuation?: string): Promise<void> {
    const session = this.session;
    if (!session) return;
    const { signal, epoch } = this.start("Searching…");
    try {
      const page = await session.page(query, signal, continuation);
      if (!this.interaction.isCurrent(epoch)) return;
      this.draw(page);
      // Only a fresh response qualifies, never a redraw after a note or a cursor expired.
      const offered = continuation === undefined && page.ready && page.rows.length === 0
        && page.continuation === null && this.offerRetry(query);
      this.setStatus(offered ? hostSearchRetryStatus(page.status) : page.status, continuation !== undefined);
    } catch (error) {
      // A refused first search leaves the focus alone, so the words can be corrected at once.
      if (this.interaction.isCurrent(epoch)) this.showFailure(hostSearchFailure(error), undefined, continuation !== undefined);
    } finally {
      this.finish(epoch);
    }
  }

  private async openRow(index: number): Promise<void> {
    const session = this.session;
    const ref = this.displayed?.rows[index]?.noteRef;
    if (!session || ref === undefined) return;
    const action = ++this.userActions;
    const { signal, epoch } = this.start("Opening the note…");
    try {
      await session.open(ref, signal);
      // The note is open. Close unless the user has moved on since the click: an
      // invalidation after the hand-off to Obsidian does not count (H-1).
      if (this.userActions === action && this.view) this.close();
    } catch (error) {
      if (this.interaction.isCurrent(epoch)) this.showFailure(hostSearchFailure(error), index);
    } finally {
      this.finish(epoch);
    }
  }

  private showFailure(failure: HostSearchFailure, index?: number, focus = true): void {
    // An ordinary denial clears this view only; whole-view loss arrives as an invalidation.
    if (failure.action === "clear" || failure.action === "access_lost") {
      this.activeQuery = null;
      this.draw(null);
    }
    if (failure.action === "discard_continuation" && this.displayed) {
      this.draw({ ...this.displayed, continuation: null });
    }
    if (failure.action === "discard_result" && index !== undefined && this.displayed) {
      const page = { ...this.displayed, rows: this.displayed.rows.filter((_, i) => i !== index) };
      this.draw({ ...page, status: hostSearchPageStatus(page, true) });
    }
    const message = failure.action === "access_lost" && !this.resultsShown ? HOST_SEARCH_NO_ACCESS : failure.message;
    this.setStatus(message ?? this.displayed?.status ?? HOST_SEARCH_IDLE, focus && message !== undefined);
  }

  private setStatus(text: string, focus = false): void {
    if (!this.view) return;
    this.view.status.textContent = text;
    if (focus) this.view.status.focus();
  }

  private start(message: string): { signal: AbortSignal; epoch: number } {
    this.cancel();
    this.operation = new AbortController();
    if (this.view) this.view.pageControls.disabled = true;
    this.setStatus(message);
    return { signal: this.operation.signal, epoch: this.interaction.begin() };
  }

  private finish(epoch: number): void {
    if (!this.interaction.isCurrent(epoch)) return;
    this.operation = null;
    if (this.view) this.view.pageControls.disabled = false;
  }

  private cancel(): void {
    this.interaction.invalidate();
    const previous = this.operation;
    this.operation = null;
    previous?.abort();
  }
}
