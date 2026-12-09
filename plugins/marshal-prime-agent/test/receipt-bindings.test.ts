import { expect, test } from "bun:test";
import extension from "../src/index.ts";
import { ToolExecutionComponent } from "../node_modules/@earendil-works/pi-coding-agent/dist/modes/interactive/components/tool-execution.js";
import { initTheme } from "../node_modules/@earendil-works/pi-coding-agent/dist/modes/interactive/theme/theme.js";

test("extension registers native receipts and does not claim an offline send succeeded", async () => {
  const renderers = new Map<string, unknown>();
  const tools = new Map<string, any>();
  await extension({
    on() {}, registerCommand() {},
    registerMessageRenderer: (name: string, renderer: unknown) => renderers.set(name, renderer),
    registerTool: (tool: any) => tools.set(tool.name, tool),
  } as never);
  expect([...renderers.keys()]).toEqual(["marshal-channel", "marshal-inbox"]);
  const tool = tools.get("marshal_send_message");
  const call = tool.renderCall({ to: "requested-alias", body: "secret body" }, {}, { isPartial: true });
  expect(call.render(200).join("\n")).toContain("Marshal · Sending to requested-alias");
  expect(tool.renderCall({ to: "requested-alias" }, {}, { isPartial: false }).render(200).join("\n").trim()).toBe("");
  const result = await tool.execute("test-call", { to: "requested-alias", body: "secret body" });
  expect(result.content[0].text).toBe("marshal: not connected");
  const rendered = tool.renderResult(result, { expanded: true, isPartial: false }, {}, { isError: false, args: { to: "requested-alias" } }).render(200).join("\n");
  expect(rendered).toContain("Marshal · Message not sent");
  expect(rendered).toContain("marshal: not connected");
  expect(rendered).not.toContain("Sent to");

  initTheme("dark", false);
  const row = new ToolExecutionComponent(tool.name, "fixture-call", { to: "requested-alias", body: "secret body" }, {}, tool, { requestRender() {} } as never, process.cwd());
  expect(row.render(200).join("\n")).toContain("Marshal · Sending to requested-alias");
  row.setArgsComplete();
  row.markExecutionStarted();
  expect(row.render(200).join("\n")).toContain("Marshal · Sending to requested-alias");
  row.updateResult({
    isError: false, content: [{ type: "text", text: "unchanged model result" }],
    details: { accepted: true, recipientSessionId: "recipient-canonical", body: "secret body", livePush: "delivered", wake: "not_needed" },
  });
  const completed = row.render(200).join("\n");
  expect(completed).toContain("Marshal · Sent to agent");
  expect(completed).not.toContain("Sending");
  expect(completed).not.toContain("secret body");
  row.setExpanded(true);
  const expanded = row.render(200).join("\n");
  expect(expanded).toContain("recipient-canonical");
  expect(expanded).toContain("secret body");
});
