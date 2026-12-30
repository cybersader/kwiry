// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only
import { describe, expect, it } from "vitest";

import { KwiryApiError, KwiryClient, type Transport } from "../src/api";

interface Call {
  url: string;
  method: string;
  headers: Record<string, string>;
  body?: string;
}

const TOKEN_A = "A".repeat(43);
const TOKEN_B = "B".repeat(43);

function mockTransport(
  status: number,
  responseBody: unknown,
  responseHeaders: Record<string, string> = {},
): { transport: Transport; calls: Call[] } {
  const calls: Call[] = [];
  const transport: Transport = async (options) => {
    calls.push(options);
    return { status, text: JSON.stringify(responseBody), headers: responseHeaders };
  };
  return { transport, calls };
}

const HIT = {
  chunk_id: "c1",
  vault_id: "notes",
  path: "a/b.md",
  format: "markdown",
  coverage: "indexed-complete",
  locator: null,
  heading_path: ["A", "B"],
  score: 1.5,
  excerpt: "text",
  frontmatter: {},
};

function client(transport: Transport, tokenProvider = () => TOKEN_A): KwiryClient {
  return new KwiryClient({
    baseUrl: "http://127.0.0.1:32189",
    tokenProvider,
    transport,
  });
}

describe("KwiryClient.search", () => {
  it("sends an authenticated POST with mode and limit", async () => {
    const { transport, calls } = mockTransport(200, { hits: [HIT], next_cursor: null });
    const response = await client(transport).search({ q: "query", mode: "hybrid" });

    expect(response.hits).toHaveLength(1);
    expect(calls).toHaveLength(1);
    const call = calls[0]!;
    expect(call.url).toBe("http://127.0.0.1:32189/v0/search");
    expect(call.method).toBe("POST");
    expect(call.headers["Authorization"]).toBe(`Bearer ${TOKEN_A}`);
    expect(JSON.parse(call.body!)).toEqual({ q: "query", mode: "hybrid", limit: 20 });
  });

  it("reads closed field-policy headers without widening the frozen response body", async () => {
    const { transport } = mockTransport(200, {
      hits: [HIT],
      next_cursor: null,
      extraction_policy_fingerprint: "a".repeat(64),
    }, {
      "X-Kwiry-Lexical-Profile": "lexical-v2",
      "X-Kwiry-Field-Scope": "name",
      "X-Kwiry-Field-Emphasis": "title",
      "X-Kwiry-Lexical-Match-Quality": "partial_only",
    });
    await expect(client(transport).searchWithPolicy({
      q: "in:name >title query",
      mode: "lexical",
    })).resolves.toMatchObject({
      queryPolicy: {
        lexical_profile: "lexical-v2",
        scope: "name",
        emphasis: "title",
      },
      lexicalMatchQuality: "partial_only",
      response: { hits: [{ chunk_id: "c1" }] },
    });
  });

  it("rejects partial or unknown field-policy headers", async () => {
    const { transport } = mockTransport(200, { hits: [], next_cursor: null }, {
      "x-kwiry-lexical-profile": "lexical-v2",
    });
    const error = await client(transport)
      .searchWithPolicy({ q: "query", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_response");
  });

  it("rejects lexical match-quality values outside the closed header vocabulary", async () => {
    const { transport } = mockTransport(200, { hits: [], next_cursor: null }, {
      "x-kwiry-lexical-match-quality": "best_effort",
    });
    const error = await client(transport)
      .searchWithPolicy({ q: "query", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_response");
  });

  it("leaves lexical match quality unavailable when an older daemon omits the header", async () => {
    const { transport } = mockTransport(200, { hits: [], next_cursor: null });
    await expect(client(transport).searchWithPolicy({ q: "query", mode: "lexical" }))
      .resolves.toMatchObject({ lexicalMatchQuality: null });
  });

  it("reads the token provider fresh for every authenticated request", async () => {
    const { transport, calls } = mockTransport(200, { hits: [], next_cursor: null });
    const tokens = [TOKEN_A, TOKEN_B];
    const rotating = client(transport, () => tokens.shift()!);

    await rotating.search({ q: "first", mode: "lexical" });
    await rotating.search({ q: "second", mode: "lexical" });

    expect(calls.map((call) => call.headers["Authorization"])).toEqual([
      `Bearer ${TOKEN_A}`,
      `Bearer ${TOKEN_B}`,
    ]);
  });

  it("includes filters only when non-empty", async () => {
    const { transport, calls } = mockTransport(200, { hits: [], next_cursor: null });
    const kwiry = client(transport);
    await kwiry.search({ q: "a", mode: "lexical", filters: {} });
    await kwiry.search({ q: "a", mode: "lexical", filters: { vault_id: "notes" } });
    expect(JSON.parse(calls[0]!.body!)).not.toHaveProperty("filters");
    expect(JSON.parse(calls[1]!.body!).filters).toEqual({ vault_id: "notes" });
  });

  it.each([
    "invalid_query",
    "invalid_field_control",
  ])("maps %s to a typed safe message without echoing private input", async (code) => {
    const { transport } = mockTransport(400, {
      error: { code, message: "private sentinel query" },
    });
    const error = await client(transport)
      .search({ q: "private sentinel query", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe(code);
    expect(error.message).not.toContain("sentinel");
  });

  it("maps transport failure to a generic daemon_unreachable error", async () => {
    const transport: Transport = async () => {
      throw new Error("private transport detail");
    };
    const error = await client(transport)
      .search({ q: "a", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("daemon_unreachable");
    expect(error.message).not.toContain("private transport detail");
  });

  it("rejects malformed successful response shapes", async () => {
    const { transport } = mockTransport(200, { hits: [{ ...HIT, path: 42 }], next_cursor: null });
    const error = await client(transport)
      .search({ q: "a", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_response");
  });

  it("preserves bounded daemon heading paths exactly", async () => {
    const headingPath = Array.from({ length: 64 }, (_, index) =>
      index === 63 ? "h".repeat(1_024) : `h${index}`);
    const { transport } = mockTransport(200, {
      hits: [{ ...HIT, heading_path: headingPath }],
      next_cursor: null,
    });

    await expect(client(transport).search({ q: "a", mode: "lexical" })).resolves.toMatchObject({
      hits: [{ heading_path: headingPath }],
    });
  });

  it.each([
    ["a deep path", Array.from({ length: 65 }, (_, index) => `h${index}`)],
    ["a long component", ["h".repeat(1_025)]],
    ["an empty component", [""]],
  ])("normalizes %s from a daemon to source-level navigation", async (_name, headingPath) => {
    const { transport } = mockTransport(200, {
      hits: [{ ...HIT, heading_path: headingPath }],
      next_cursor: null,
    });

    await expect(client(transport).search({ q: "a", mode: "lexical" })).resolves.toMatchObject({
      hits: [{ heading_path: [] }],
    });
  });

  it.each([
    ["a non-array", "Heading"],
    ["a non-string component", ["Heading", 42]],
  ])("rejects %s in a daemon heading path", async (_name, headingPath) => {
    const { transport } = mockTransport(200, {
      hits: [{ ...HIT, heading_path: headingPath }],
      next_cursor: null,
    });
    const error = await client(transport)
      .search({ q: "a", mode: "lexical" })
      .catch((caught) => caught);

    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_response");
  });

  it("parses the closed source format and Base view locator", async () => {
    const baseHit = {
      ...HIT,
      path: "projects.base",
      format: "base",
      locator: { kind: "base_view", view: "Active" },
    };
    const { transport } = mockTransport(200, { hits: [baseHit], next_cursor: null });
    await expect(client(transport).search({ q: "a", mode: "lexical" })).resolves.toMatchObject({
      hits: [{ format: "base", locator: { kind: "base_view", view: "Active" } }],
    });
  });

  it("parses a PDF page locator", async () => {
    const pdfHit = {
      ...HIT,
      path: "papers/report.pdf",
      format: "pdf",
      heading_path: [],
      locator: { kind: "pdf_page", page: 7 },
    };
    const { transport } = mockTransport(200, { hits: [pdfHit], next_cursor: null });
    await expect(client(transport).search({ q: "a", mode: "lexical" })).resolves.toMatchObject({
      hits: [{ format: "pdf", locator: { kind: "pdf_page", page: 7 } }],
    });
  });

  it("parses an HTML hit without inventing a locator", async () => {
    const htmlHit = {
      ...HIT,
      path: "site/index.htm",
      format: "html",
      heading_path: ["Reader heading"],
      locator: null,
      frontmatter: { title: "Canonical Portal" },
    };
    const { transport } = mockTransport(200, { hits: [htmlHit], next_cursor: null });
    await expect(client(transport).search({ q: "portal", mode: "lexical" })).resolves.toMatchObject({
      hits: [{
        path: "site/index.htm",
        format: "html",
        locator: null,
        frontmatter: { title: "Canonical Portal" },
      }],
    });
  });

  it("accepts source-bounded HTML titles beyond the exact-title ceiling", async () => {
    const title = "x".repeat(4_097);
    const htmlHit = {
      ...HIT,
      path: "site/index.html",
      format: "html",
      heading_path: [],
      locator: null,
      frontmatter: { title },
    };
    const { transport } = mockTransport(200, { hits: [htmlHit], next_cursor: null });
    await expect(client(transport).search({ q: "portal", mode: "lexical" })).resolves.toMatchObject({
      hits: [{ format: "html", frontmatter: { title } }],
    });
  });

  it.each([
    { format: "epub" },
    { format: "html", path: "site/index.html", locator: { kind: "pdf_page", page: 1 } },
    { locator: { kind: "base_view", view: "Active" } },
    { locator: { kind: "page", page: 3 } },
    { locator: { kind: "base_view", view: "" } },
    // A page locator on a Markdown hit: the kind is real but the pairing is not.
    { locator: { kind: "pdf_page", page: 3 } },
    // Pages are 1-based and integral; a `u32` field cannot carry these.
    { format: "pdf", path: "paper.pdf", locator: { kind: "pdf_page", page: 0 } },
    { format: "pdf", path: "paper.pdf", locator: { kind: "pdf_page", page: -1 } },
    { format: "pdf", path: "paper.pdf", locator: { kind: "pdf_page", page: 1.5 } },
    { format: "pdf", path: "paper.pdf", locator: { kind: "pdf_page", page: "3" } },
    // The exact-key rule holds on the new variant as well.
    { format: "pdf", path: "paper.pdf", locator: { kind: "pdf_page", page: 3, view: "x" } },
  ])("rejects an invalid format or locator projection: %j", async (overrides) => {
    const { transport } = mockTransport(200, {
      hits: [{ ...HIT, ...overrides }],
      next_cursor: null,
    });
    const error = await client(transport)
      .search({ q: "a", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_response");
  });

  it("rejects non-loopback and path-bearing daemon URLs", () => {
    const { transport } = mockTransport(200, {});
    expect(
      () => new KwiryClient({
        baseUrl: "https://example.com",
        tokenProvider: () => TOKEN_A,
        transport,
      }),
    ).toThrow(/loopback/i);
    expect(
      () => new KwiryClient({
        baseUrl: "http://127.0.0.1:32189/redirect",
        tokenProvider: () => TOKEN_A,
        transport,
      }),
    ).toThrow(/loopback/i);
  });

  it("health does not read a token", async () => {
    const { transport } = mockTransport(200, { status: "ok", extra_field: true });
    let tokenReads = 0;
    const kwiry = client(transport, () => {
      tokenReads += 1;
      return TOKEN_A;
    });
    expect(await kwiry.health()).toBe(true);
    expect(tokenReads).toBe(0);
  });

  it("ignores unknown additive fields across status, vault, model, format counts, hits, frontmatter, and errors without leaking them", async () => {
    const emptyCoverage = {
      "indexed-complete": 0,
      "indexed-partial": 0,
      "skipped-no-extractable-text": 0,
      unreadable: 0,
      quarantined: 0,
    };
    const statusPayload = {
      state: "ready",
      version: "0.1.0",
      generation: "gen-1",
      chunking_version: 2,
      extraction_policy_fingerprint: "a".repeat(64),
      extraction_policy: { markdown: "portable" },
      format_identities: { markdown: "markdown=portable@1" },
      future_flag: true,
      documents: 3,
      chunks: 5,
      source_format_counts: {
        markdown: { ...emptyCoverage, "indexed-complete": 1, future_bucket: 9 },
        text: emptyCoverage,
        base: emptyCoverage,
        canvas: emptyCoverage,
        docx: emptyCoverage,
        excalidraw: emptyCoverage,
        pdf: emptyCoverage,
        excel: emptyCoverage,
        html: emptyCoverage,
        epub: { ...emptyCoverage, "indexed-complete": 2 },
      },
      last_sync: "2026-01-01T00:00:00Z",
      dirty: false,
      rebuilding: false,
      model: { name: "bge-small", version: "v1", extra_model: "ignored" },
      vaults: [{
        vault_id: "notes",
        room: null,
        documents: 3,
        chunks: 5,
        last_sync: "2026-01-01T00:00:00Z",
        dirty: false,
        warning_count: 0,
        last_error: null,
        ignore_rules: true,
      }],
    };
    const status = await client(mockTransport(200, statusPayload).transport).status();
    expect(status.documents).toBe(3);
    expect(status).not.toHaveProperty("extraction_policy_fingerprint");
    expect(status).not.toHaveProperty("future_flag");
    expect(status.model).toEqual({ name: "bge-small", version: "v1" });
    expect(status.vaults[0]).not.toHaveProperty("ignore_rules");
    expect(status.source_format_counts).not.toHaveProperty("epub");
    expect(status.source_format_counts.markdown).not.toHaveProperty("future_bucket");

    const searchPayload = {
      hits: [{
        ...HIT,
        room_id: "room-a",
        future_hit_field: "ignored",
        frontmatter: { title: "Known", future_fm: "ignored" },
      }],
      next_cursor: null,
      extraction_policy_fingerprint: "a".repeat(64),
      future_envelope: 123,
    };
    const search = await client(mockTransport(200, searchPayload).transport)
      .search({ q: "a", mode: "lexical" });
    expect(search).not.toHaveProperty("future_envelope");
    expect(search.hits[0]).not.toHaveProperty("room_id");
    expect(search.hits[0]).not.toHaveProperty("future_hit_field");
    expect(search.hits[0]?.frontmatter).toEqual({ title: "Known" });

    const error = await client(mockTransport(400, {
      error: { code: "invalid_query", message: "bad", resource_indexes: [0] },
      extra: true,
    }).transport).search({ q: "a", mode: "lexical" }).catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.code).toBe("invalid_query");
  });

  it("still refuses missing or wrongly typed known fields in status and vault status", async () => {
    const emptyCoverage = {
      "indexed-complete": 0,
      "indexed-partial": 0,
      "skipped-no-extractable-text": 0,
      unreadable: 0,
      quarantined: 0,
    };
    const baseStatus = {
      state: "ready",
      version: "0.1.0",
      generation: "gen-1",
      chunking_version: 2,
      documents: 0,
      chunks: 0,
      source_format_counts: {
        markdown: emptyCoverage,
        text: emptyCoverage,
        base: emptyCoverage,
        canvas: emptyCoverage,
        docx: emptyCoverage,
        excalidraw: emptyCoverage,
        pdf: emptyCoverage,
        excel: emptyCoverage,
        html: emptyCoverage,
      },
      last_sync: null,
      dirty: false,
      rebuilding: false,
      model: null,
      vaults: [{
        vault_id: "notes",
        room: null,
        documents: 0,
        chunks: 0,
        last_sync: null,
        dirty: false,
        warning_count: 0,
        last_error: null,
      }],
    };

    const missingGeneration = { ...baseStatus, generation: undefined };
    await expect(client(mockTransport(200, missingGeneration).transport).status())
      .rejects.toMatchObject({ code: "invalid_response" });

    const wrongVaultDirty = {
      ...baseStatus,
      vaults: [{ ...baseStatus.vaults[0], dirty: "no" }],
    };
    await expect(client(mockTransport(200, wrongVaultDirty).transport).status())
      .rejects.toMatchObject({ code: "invalid_response" });
  });
});
