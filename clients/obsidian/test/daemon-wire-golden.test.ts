// SPDX-FileCopyrightText: 2026 cybersader
// SPDX-License-Identifier: GPL-3.0-only

import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

import { KwiryApiError, KwiryClient, type Transport } from "../src/api";

const EXPECTED_FIXTURES = [
  "error-invalid-query.json",
  "health.json",
  "search.json",
  "status.json",
] as const;

const fixtureDirectory = fileURLToPath(
  new URL("./fixtures/daemon-wire/", import.meta.url),
);

function readFixtureText(name: string): string {
  return readFileSync(`${fixtureDirectory}/${name}`, "utf8").replace(/\r\n/gu, "\n");
}

function makeClient(status: number, text: string): KwiryClient {
  const transport: Transport = async () => ({ status, text, headers: {} });
  return new KwiryClient({
    baseUrl: "http://127.0.0.1:32189",
    tokenProvider: () => "A".repeat(43),
    transport,
  });
}

describe("Real daemon wire golden fixtures", () => {
  it("tracks the complete daemon wire fixture set", () => {
    const names = readdirSync(fixtureDirectory)
      .filter((name) => name.endsWith(".json"))
      .sort();
    expect(names).toEqual(EXPECTED_FIXTURES);
  });

  it("parses the real /v0/health golden", async () => {
    const client = makeClient(200, readFixtureText("health.json"));
    await expect(client.health()).resolves.toBe(true);
  });

  it("parses the real /v0/status golden and drops unknown daemon fields", async () => {
    const raw = readFixtureText("status.json");
    const parsedRaw = JSON.parse(raw) as Record<string, unknown>;
    expect(parsedRaw).toHaveProperty("extraction_policy_fingerprint");
    expect(parsedRaw).toHaveProperty("extraction_policy");
    expect(parsedRaw).toHaveProperty("format_identities");

    const status = await makeClient(200, raw).status();
    expect(status.state).toBe("ready");
    expect(status.documents).toBe(1);
    expect(status.vaults).toHaveLength(1);
    expect(status.vaults[0]?.vault_id).toBe("notes");
    expect(status).not.toHaveProperty("extraction_policy_fingerprint");
    expect(status).not.toHaveProperty("extraction_policy");
    expect(status).not.toHaveProperty("format_identities");
  });

  it("parses the real /v0/search golden and drops unknown envelope fields", async () => {
    const raw = readFixtureText("search.json");
    const response = await makeClient(200, raw).search({ q: "heliograph", mode: "lexical" });
    expect(response.hits).toHaveLength(1);
    expect(response.hits[0]).toMatchObject({
      vault_id: "notes",
      path: "notes/hello.md",
      format: "markdown",
      coverage: "indexed-complete",
      locator: null,
      frontmatter: {
        title: "Golden Lantern",
        tags: ["fixture"],
        status: "active",
      },
    });
    expect(response).not.toHaveProperty("extraction_policy_fingerprint");
  });

  it("parses the real /v0/search error golden into a typed safe error", async () => {
    const raw = readFixtureText("error-invalid-query.json");
    const error = await makeClient(400, raw)
      .search({ q: "   ", mode: "lexical" })
      .catch((caught) => caught);
    expect(error).toBeInstanceOf(KwiryApiError);
    expect(error.status).toBe(400);
    expect(error.code).toBe("invalid_query");
  });
});
