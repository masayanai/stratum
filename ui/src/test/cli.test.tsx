import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent, { type UserEvent } from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { CliStatus, StratumApi } from "../api";
import { DesktopRequiredError } from "../api/errors";
import { createMockApi } from "../api/mock";
import { App } from "../App";
import { ApiContext } from "../lib/api-context";

const ENDPOINT = "127.0.0.1:49152";
const OFF: CliStatus = { enabled: false, running: false, protocol_version: 1, endpoint: null, error: null };
const ON: CliStatus = { ...OFF, enabled: true, running: true, endpoint: ENDPOINT };

let api: StratumApi;
let backend: CliStatus;
beforeEach(() => {
  api = createMockApi({ live: false });
  backend = OFF;
  vi.spyOn(api, "getCliStatus").mockImplementation(async () => backend);
  vi.spyOn(api, "setCliEnabled").mockImplementation(async (on) => (backend = on ? ON : OFF));
});
afterEach(() => vi.restoreAllMocks());

/** The backend answers the next change with a failure it describes itself. */
const failNext = (status: CliStatus) => vi.mocked(api.setCliEnabled).mockImplementationOnce(async () => (backend = status));

async function start() {
  const user = userEvent.setup();
  render(
    <ApiContext value={api}>
      <App />
    </ApiContext>,
  );
  await screen.findByRole("heading", { level: 1 });
  return user;
}
async function open(rail: string) {
  const user = await start();
  await user.click(await screen.findByRole("button", { name: rail }));
  return user;
}
const dialog = () => within(screen.getByRole("dialog", { name: "CLI access" }));
const toggle = () => {
  const root = dialog();
  return (root.queryByRole<HTMLInputElement>("switch", { name: "Allow CLI access" }) ??
    root.queryByRole<HTMLInputElement>("checkbox", { name: "Allow CLI access" }))!;
};
const shown = () => [toggle().checked, dialog().getByRole("status").textContent];
/** The buttons under the status, without the ones that copy. */
const actions = () => dialog().getAllByRole("button", { name: /^(Turn|Try|Close)/ }).map((b) => b.textContent);
const press = (user: UserEvent, name: string) => user.click(dialog().getByRole("button", { name }));
const requests = () => vi.mocked(api.setCliEnabled).mock.calls.map(([on]) => on);

const SAVED_ON = "Not accepting connections, but access may still be saved as allowed and start when Stratum restarts.";
const UNKNOWN = "This window is not accepting connections, but the saved choice is unknown. If it was on, access may start when Stratum restarts.";
const BOTH = ["Turn on", "Turn off and save", "Close"];
const SAFE = ["Turn off and save", "Close"];

it("turns on and off from the rail, says what it allows, and returns focus", async () => {
  const user = await open("CLI access: off");
  expect(shown()).toEqual([false, "Off. No connections are accepted."]);
  const scope = document.getElementById(toggle().getAttribute("aria-describedby")!)?.textContent;
  expect(scope).toMatch(/AI agents.*every trajectory.*Only this computer.*model provider.*new access token/);
  expect(dialog().queryByText("stratum-cli status")).toBeNull();

  await user.click(toggle());
  expect(shown()).toEqual([true, "On. Accepting connections."]);
  expect(screen.getByRole("dialog").textContent).not.toContain(ENDPOINT);

  await user.click(toggle());
  expect(vi.mocked(api.setCliEnabled).mock.calls).toEqual([[true], [false]]);
  expect(shown()).toEqual([false, "Off. No connections are accepted."]);
  await user.click(dialog().getByRole("button", { name: "Close" }));
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "CLI access: off" }));
});

it("closes on Escape without touching the trajectory behind it", async () => {
  await open("CLI access: off");
  const before = location.href;
  // Browsers turn Escape into a cancel event on the open dialog; jsdom does not.
  act(() => void screen.getByRole("dialog").dispatchEvent(new Event("cancel", { cancelable: true })));
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(location.href).toBe(before);
});

it("copies the check and the install command, and says when it cannot", async () => {
  backend = ON;
  const user = await open("CLI access: on");
  await user.click(dialog().getByRole("button", { name: "Copy stratum-cli status" }));
  expect(await navigator.clipboard.readText()).toBe("stratum-cli status");
  expect(dialog().getByRole("button", { name: "Copied" })).toBeTruthy();
  expect(dialog().getByText(/add that folder to PATH.*does not include it/)).toBeTruthy();
  vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(new Error("denied"));
  await user.click(dialog().getByRole("button", { name: /^Copy cargo install/ }));
  expect(await dialog().findByRole("button", { name: "Copy failed" })).toBeTruthy();
});

it("opens from the palette without changing anything, and holds back other shortcuts", async () => {
  const user = await start();
  await user.keyboard("{Meta>}k{/Meta}");
  await user.type(screen.getByRole("combobox", { name: "" }), "ターミナル");
  await user.click(screen.getByRole("option", { name: "CLI access" }));
  expect(api.setCliEnabled).not.toHaveBeenCalled();
  await user.keyboard("{Meta>}k{/Meta}3");
  expect(screen.getAllByRole("dialog")).toHaveLength(1);
  expect(screen.getByRole("tab", { name: "Trajectory", selected: true })).toBeTruthy();
});

it("keeps the confirmed state while a change runs, ignores repeats, and outlasts the dialog", async () => {
  let finish = (_: CliStatus) => {};
  vi.mocked(api.setCliEnabled).mockImplementation(() => new Promise((resolve) => (finish = resolve)));
  const user = await open("CLI access: off");
  await user.click(toggle());
  await user.click(toggle());
  expect(api.setCliEnabled).toHaveBeenCalledTimes(1);
  expect(shown()).toEqual([false, "Turning on"]);
  await user.click(dialog().getByRole("button", { name: "Close" }));
  await act(async () => finish(ON));
  expect(screen.getByRole("button", { name: "CLI access: on" })).toBeTruthy();
});

it("drops the reply of a check that a change has overtaken", async () => {
  const user = await open("CLI access: off");
  await user.click(dialog().getByRole("button", { name: "Close" }));
  let answer = (_: CliStatus) => {};
  vi.mocked(api.getCliStatus).mockImplementationOnce(() => new Promise((resolve) => (answer = resolve)));
  await user.click(screen.getByRole("button", { name: "CLI access: off" }));
  await user.click(toggle());
  await act(async () => answer(OFF));
  expect(shown()).toEqual([true, "On. Accepting connections."]);
});

it.each([
  ["still listening", { ...ON, error: "Busy." }, true, "Accepting connections, but Stratum reported a problem. Busy.", SAFE],
  ["stopped but not saved", { ...OFF, enabled: true, error: "Disk full." }, true, `${SAVED_ON} Disk full.`, BOTH],
  ["not cleaned up", { ...OFF, error: "Denied." }, false, `${UNKNOWN} Denied.`, SAFE],
] as const)("reports a failure to turn off, the same after a reload, and finishes it without turning on: %s", async (_, answer, checked, text, offered) => {
  backend = ON;
  const user = await open("CLI access: on");
  failNext(answer);
  await user.click(toggle());
  expect([shown(), actions()]).toEqual([[checked, text], offered]);
  cleanup();
  const again = await open("CLI access: needs attention");
  expect([shown(), actions()]).toEqual([[checked, text], offered]);

  await press(again, "Turn off and save");
  expect(requests()).toEqual([false, false]);
  expect([shown(), actions()]).toEqual([[false, "Off. No connections are accepted."], ["Close"]]);
  expect(document.activeElement).toBe(toggle());
});

it("does not offer to turn on a running bridge whose token could not be replaced", async () => {
  backend = { ...ON, error: "CLI mode: Denied." };
  const user = await open("CLI access: needs attention");
  expect([shown(), actions()]).toEqual([[true, "Accepting connections, but Stratum reported a problem. CLI mode: Denied."], SAFE]);
  await user.click(toggle());
  expect(requests()).toEqual([false]);
});

it.each([
  ["nothing saved", { ...OFF, error: "Locked." }, false, `${UNKNOWN} Locked.`, SAFE],
  ["saved but not listening", { ...OFF, enabled: true, error: "No port." }, true, `${SAVED_ON} No port.`, BOTH],
] as const)("reports a failure to turn on: %s", async (_, answer, checked, text, offered) => {
  const user = await open("CLI access: off");
  failNext(answer);
  await user.click(toggle());
  expect([shown(), actions()]).toEqual([[checked, text], offered]);
  expect(dialog().queryByText("stratum-cli status")).toBeNull();
});

it("starts access that is saved as allowed but not running only when asked to turn on", async () => {
  backend = { ...OFF, enabled: true, error: "No port." };
  const user = await open("CLI access: needs attention");
  await press(user, "Turn on");
  expect(requests()).toEqual([true]);
  expect(shown()).toEqual([true, "On. Accepting connections."]);
});

it("revokes an unknown saved choice directly, and keeps offering to when that fails", async () => {
  backend = { ...OFF, error: "Locked." };
  const user = await open("CLI access: needs attention");
  expect([shown(), actions()]).toEqual([[false, `${UNKNOWN} Locked.`], SAFE]);
  failNext(backend);
  await press(user, "Turn off and save");
  expect([shown(), actions()]).toEqual([[false, `${UNKNOWN} Locked.`], SAFE]);
  await press(user, "Turn off and save");
  expect(requests()).toEqual([false, false]);
  expect(shown()).toEqual([false, "Off. No connections are accepted."]);
});

it.each([
  [true, OFF, ON, "On. Accepting connections."],
  [false, ON, OFF, "Off. No connections are accepted."],
])("takes a lost reply for a success when the status confirms it: %s", async (on, before, after, text) => {
  backend = before;
  const user = await open(on ? "CLI access: off" : "CLI access: on");
  vi.mocked(api.setCliEnabled).mockImplementationOnce(async () => {
    backend = after;
    throw "Lost.";
  });
  await user.click(toggle());
  expect([shown(), actions()]).toEqual([[on, text], ["Close"]]);
});

it("prefers the backend's own account of a change whose reply was lost", async () => {
  backend = ON;
  const user = await open("CLI access: on");
  vi.mocked(api.setCliEnabled).mockImplementationOnce(async () => {
    backend = { ...OFF, enabled: true, error: "Disk full." };
    throw "Lost.";
  });
  await user.click(toggle());
  expect([shown(), actions()]).toEqual([[true, `${SAVED_ON} Disk full.`], BOTH]);
});

it.each([
  ["en", "CLI access: off", "CLI access: needs attention", "Turn off and save", "The change could not be confirmed, so CLI access may be on or off. Connections may still be accepted. Lost.", "Off. No connections are accepted."],
  ["ja", "CLI アクセス：オフ", "CLI アクセス：要確認", "オフにして保存", "変更の結果を確認できないため、CLI アクセスがオンかオフかわかりません。まだ接続を受け付けている可能性があります。Lost.", "オフです。接続は受け付けません。"],
])("calls the outcome unknown when both the change and the status go unanswered: %s", async (locale, rail, attention, revoke, unknown, off) => {
  localStorage.setItem("stratum.locale", locale);
  const user = await open(rail);
  const box = () => screen.getByRole<HTMLInputElement>("switch");
  const text = () => within(screen.getByRole("dialog")).getByRole("status").textContent;
  vi.mocked(api.setCliEnabled).mockImplementationOnce(async () => {
    backend = ON; // It did turn on.
    throw "Lost.";
  });
  vi.mocked(api.getCliStatus).mockRejectedValueOnce("Lost too.");
  await user.click(box());
  const unknownBox = screen.getByRole<HTMLInputElement>("checkbox");
  expect(text()).toBe(unknown);
  expect([unknownBox.indeterminate, unknownBox.disabled]).toEqual([true, true]);
  expect(unknownBox.hasAttribute("aria-disabled")).toBe(false);
  expect(screen.getByRole("button", { name: attention })).toBeTruthy();

  await user.click(screen.getByRole("button", { name: revoke }));
  expect(requests()).toEqual([true, false]);
  expect(backend).toEqual(OFF);
  expect([text(), box().indeterminate, box().checked]).toEqual([off, false, false]);
});

it("does not claim to be off when turning off gets no answer", async () => {
  backend = ON;
  const user = await open("CLI access: on");
  vi.mocked(api.setCliEnabled).mockRejectedValueOnce("Timed out.");
  await user.click(toggle());
  const text = "Could not turn off CLI access. Connections may still be accepted. Timed out.";
  expect([shown(), actions()]).toEqual([[true, text], SAFE]);
  await press(user, "Turn off and save");
  expect(requests()).toEqual([false, false]);
  expect(toggle().checked).toBe(false);
});

it("checks again once at a time when the status cannot be read", async () => {
  vi.mocked(api.getCliStatus).mockRejectedValue("unknown command");
  const user = await open("CLI access: needs attention");
  await waitFor(() => expect(shown()).toEqual([false, "Could not check CLI access. Connections may be accepted. unknown command"]));
  expect(toggle().disabled).toBe(true);
  let answer = (_: CliStatus) => {};
  vi.mocked(api.getCliStatus).mockClear().mockImplementation(() => new Promise((resolve) => (answer = resolve)));
  await press(user, "Try again");
  await press(user, "Try again");
  expect(api.getCliStatus).toHaveBeenCalledTimes(1);
  expect(shown()).toEqual([false, "Checking"]);
  await act(async () => answer(ON));
  expect(shown()).toEqual([true, "On. Accepting connections."]);
  expect(requests()).toEqual([]);
});

it("can turn off while the status is unreadable, even during a check", async () => {
  vi.mocked(api.getCliStatus).mockRejectedValue("unknown command");
  const user = await open("CLI access: needs attention");
  await waitFor(() => expect(actions()).toEqual(["Try again", "Turn off and save", "Close"]));
  vi.mocked(api.getCliStatus).mockImplementation(() => new Promise(() => {}));
  await press(user, "Try again");
  await press(user, "Turn off and save");
  expect(requests()).toEqual([false]);
  expect([shown(), actions()]).toEqual([[false, "Off. No connections are accepted."], ["Close"]]);
});

it.each(["CLI access", "Search and commands"])("makes way for the import sheet when files are dropped: %s", async (name) => {
  let drop = (_: string[]) => {};
  vi.spyOn(api, "onFilesDropped").mockImplementation((handler) => ((drop = handler), () => {}));
  const user = await start();
  if (name === "CLI access") await user.click(await screen.findByRole("button", { name: "CLI access: off" }));
  else await user.keyboard("{Meta>}k{/Meta}");
  const labels = () => screen.getAllByRole("dialog").map((d) => d.getAttribute("aria-label"));
  expect(labels()).toEqual([name]);
  act(() => drop(["/a.jsonl"]));
  expect(labels()).toEqual(["Import or export"]);
});

it("reads in Japanese", async () => {
  localStorage.setItem("stratum.locale", "ja");
  backend = ON;
  const user = await open("CLI アクセス：オン");
  const ja = within(screen.getByRole("dialog", { name: "CLI アクセス" }));
  expect(ja.getByRole("status").textContent).toBe("オンです。接続を受け付けています。");
  expect(ja.getByRole("button", { name: "stratum-cli status をコピー" })).toBeTruthy();
  failNext({ ...OFF, enabled: true, error: "Disk full." });
  await user.click(ja.getByRole("switch", { name: "CLI アクセスを許可" }));
  expect(ja.getByRole("status").textContent).toMatch(/許可する設定が保存されたままの可能性があります。.*Disk full\.$/);
  await user.click(ja.getByRole("button", { name: "オフにして保存" }));
  expect(requests()).toEqual([false, false]);
  expect(ja.getByRole("status").textContent).toBe("オフです。接続は受け付けません。");
});

it.each([
  ["en", "CLI access: off", "CLI access needs the desktop app. This browser preview uses sample data."],
  ["ja", "CLI アクセス：オフ", "CLI アクセスを使うにはデスクトップアプリが必要です。このブラウザー版では、サンプルデータを表示しています。"],
])("stays off in the browser preview, and says why: %s", async (locale, rail, text) => {
  localStorage.setItem("stratum.locale", locale);
  api = createMockApi({ live: false });
  await expect(api.rotateCliToken()).rejects.toBeInstanceOf(DesktopRequiredError);
  const user = await open(rail);
  await user.click(screen.getByRole("switch"));
  expect(screen.getByRole<HTMLInputElement>("switch").checked).toBe(false);
  expect(within(screen.getByRole("dialog")).getByRole("status").textContent).toBe(text);
  expect(await api.getCliStatus()).toEqual(OFF);
});
