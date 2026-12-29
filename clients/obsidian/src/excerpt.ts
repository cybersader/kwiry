// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only
//
// Excerpt rendering: the daemon's lexical snippets wrap matches in <b>
// tags (Tantivy SnippetGenerator); semantic fallback excerpts are plain
// text. Never render daemon text as raw HTML — parse into typed segments
// so the UI builds DOM nodes with createEl/setText only.

export interface ExcerptSegment {
  text: string;
  highlighted: boolean;
}

const HIGHLIGHT_OPEN = "<b>";
const HIGHLIGHT_CLOSE = "</b>";
/**
 * Private-use codepoints the excerpt pipeline reserves for itself. The
 * in-plugin path now emits typed segments directly and never round-trips a
 * marked string, so a note can no longer forge a highlight structurally.
 * Hydrated vault text is still scrubbed of these codepoints so they can never
 * reach the DOM and so a future marker-parsing consumer cannot be fooled.
 */
export const RESERVED_EXCERPT_MARKERS = ["", ""] as const;

export function sanitizeExcerptText(value: string): string {
  let sanitized = value;
  for (const marker of RESERVED_EXCERPT_MARKERS) {
    sanitized = sanitized.replaceAll(marker, "�");
  }
  return sanitized;
}

/**
 * Splits a daemon excerpt into plain and highlighted segments. Only the
 * daemon's own highlight element is honored; any other markup-looking
 * text is treated as literal content.
 */
export function parseExcerpt(excerpt: string): ExcerptSegment[] {
  return parseMarkedExcerpt(excerpt, HIGHLIGHT_OPEN, HIGHLIGHT_CLOSE, decodeEntities);
}

function parseMarkedExcerpt(
  excerpt: string,
  startMarker: string,
  endMarker: string,
  normalize: (text: string) => string,
): ExcerptSegment[] {
  const segments: ExcerptSegment[] = [];
  let rest = excerpt;
  while (rest.length > 0) {
    const open = rest.indexOf(startMarker);
    if (open < 0) {
      segments.push({ text: normalize(rest), highlighted: false });
      break;
    }
    const close = rest.indexOf(endMarker, open + startMarker.length);
    if (close < 0) {
      segments.push({ text: normalize(rest), highlighted: false });
      break;
    }
    if (open > 0) {
      segments.push({ text: normalize(rest.slice(0, open)), highlighted: false });
    }
    segments.push({
      text: normalize(rest.slice(open + startMarker.length, close)),
      highlighted: true,
    });
    rest = rest.slice(close + endMarker.length);
  }
  return segments.filter((segment) => segment.text.length > 0);
}

/** Tantivy HTML-escapes snippet text; undo the five standard entities. */
function decodeEntities(text: string): string {
  return text
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&#x?27;|&#39;|&apos;/g, "'")
    .replace(/&amp;/g, "&");
}

/**
 * Splits a plain excerpt so the words a person typed can be marked where they
 * appear, ignoring case and accents. This is a reading aid for sources that do
 * not say which words they matched, so it is no evidence of a match. Only whole
 * words are marked, and the text itself is never changed.
 */
export function markTypedWords(excerpt: string, query: string): ExcerptSegment[] {
  const typed = new Set(Array.from(query.matchAll(WORDS), ([word]) => foldWord(word)));
  const segments: ExcerptSegment[] = [];
  let from = 0;
  for (const match of excerpt.matchAll(WORDS)) {
    if (!typed.has(foldWord(match[0]))) continue;
    if (match.index > from) segments.push({ text: excerpt.slice(from, match.index), highlighted: false });
    from = match.index + match[0].length;
    segments.push({ text: match[0], highlighted: true });
  }
  if (from < excerpt.length) segments.push({ text: excerpt.slice(from), highlighted: false });
  return segments;
}

const WORDS = /[\p{L}\p{Nd}][\p{L}\p{Nd}\p{M}]*/gu;

function foldWord(word: string): string {
  return word.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();
}

/** Collapses whitespace for single-line row display. */
export function flattenExcerpt(segments: ExcerptSegment[]): ExcerptSegment[] {
  return segments.map((segment) => ({
    ...segment,
    text: segment.text.replace(/\s+/g, " "),
  }));
}
