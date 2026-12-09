import { expect, test } from "bun:test";
import { SessionTitles } from "../src/titles.js";

test("prefixes the corresponding session when its nickname and title are both available", async () => {
  const nicknames = new Map<string, string>([["second", "blue-fox"]]);
  const updates: [string, string][] = [];
  const titles = new SessionTitles(
    (id: string) => nicknames.get(id),
    async (id, title) => { updates.push([id, title]); },
    () => {},
  );

  titles.observe("first", "First task");
  titles.observe("second", "New session - 2026-12-08T00:00:00.000Z");
  expect(updates).toEqual([]);

  nicknames.set("first", "red-mink");
  titles.refresh();
  titles.observe("second", "Second task");
  await Bun.sleep(0);
  titles.observe("first", "red-mink · First task");
  titles.observe("first", "Renamed first task");
  expect(updates).toEqual([
    ["first", "red-mink · First task"],
    ["second", "blue-fox · Second task"],
    ["first", "red-mink · Renamed first task"],
  ]);
});
