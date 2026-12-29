// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only
import { describe, expect, it } from "vitest";

import {
  RESERVED_EXCERPT_MARKERS,
  flattenExcerpt,
  markTypedWords,
  parseExcerpt,
  sanitizeExcerptText,
} from "../src/excerpt";

describe("parseExcerpt", () => {
  it("splits daemon highlight tags into segments", () => {
    expect(parseExcerpt("say <b>hello</b> world")).toEqual([
      { text: "say ", highlighted: false },
      { text: "hello", highlighted: true },
      { text: " world", highlighted: false },
    ]);
  });

  it("treats non-highlight markup as literal text, preventing injection", () => {
    const segments = parseExcerpt('<img src=x onerror=alert(1)> and <script>x</script>');
    expect(segments.every((s) => !s.highlighted)).toBe(true);
    expect(segments.map((s) => s.text).join("")).toContain("<img src=x onerror=alert(1)>");
  });

  it("handles unclosed highlight tags as literal", () => {
    expect(parseExcerpt("broken <b>tail")).toEqual([
      { text: "broken <b>tail", highlighted: false },
    ]);
  });

  it("decodes tantivy-escaped entities", () => {
    expect(parseExcerpt("a &amp; b &lt;c&gt;")).toEqual([
      { text: "a & b <c>", highlighted: false },
    ]);
  });

  it("handles plain semantic fallback excerpts", () => {
    expect(parseExcerpt("just plain text")).toEqual([
      { text: "just plain text", highlighted: false },
    ]);
  });
});

describe("markTypedWords", () => {
  const marked = (excerpt: string, query: string) =>
    markTypedWords(excerpt, query).map(({ text, highlighted }) => highlighted ? `[${text}]` : text).join("");

  it.each([
    ["whole words only, ignoring case", "Rope, ropes and ROPE.", "rope", "[Rope], ropes and [ROPE]."],
    ["accents, in either form", "Caf\u00e9 or cafe\u0301 or cafe", "caf\u00e9", "[Caf\u00e9] or [cafe\u0301] or [cafe]"],
    ["scripts that use combining marks", "यह टिप्पणी है", "टिप्पणी", "यह [टिप्पणी] है"],
    ["a word at each end", "lark at dawn, lark", "lark", "[lark] at dawn, [lark]"],
    ["markup as literal text", "<b>rope</b> <img src=x>", "rope", "<b>[rope]</b> <img src=x>"],
    ["nothing typed", "a plain line", "", "a plain line"],
    ["no typed word present", "a plain line", "rope", "a plain line"],
  ])("marks %s", (_name, excerpt, query, expected) => {
    expect(marked(excerpt, query)).toBe(expected);
    expect(markTypedWords(excerpt, query).map(({ text }) => text).join("")).toBe(excerpt);
  });
});

describe("sanitizeExcerptText", () => {
  it("neutralizes every reserved private marker a note could contain", () => {
    const forged = `${RESERVED_EXCERPT_MARKERS[0]}forged${RESERVED_EXCERPT_MARKERS[1]} tail`;
    const sanitized = sanitizeExcerptText(forged);
    for (const marker of RESERVED_EXCERPT_MARKERS) {
      expect(sanitized).not.toContain(marker);
    }
    expect(sanitized).toContain("forged");
    expect(sanitized).toHaveLength(forged.length);
  });
});

describe("flattenExcerpt", () => {
  it("collapses newlines and runs of whitespace", () => {
    const flat = flattenExcerpt([{ text: "a\n\n  b\tc", highlighted: false }]);
    expect(flat[0]!.text).toBe("a b c");
  });
});
