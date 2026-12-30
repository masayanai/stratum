import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ExportReport, StratumApi } from "../api";
import { createMockApi } from "../api/mock";
import { App } from "../App";
import { ApiContext } from "../lib/api-context";
import { MESSAGES } from "../lib/i18n";

const EXISTS = "Output exists. Use --force to replace it.";
const PROTECTED = "Cannot export over the desktop index or CLI state";
const DEFAULT_PATH = "~/Downloads/trajectories.jsonl";

let api: StratumApi;
beforeEach(() => {
  api = createMockApi({ live: false });
  vi.spyOn(api, "exportDataset").mockImplementation(async (ids, output_path) => ({ exported: ids.length, output_path }));
});
afterEach(() => vi.restoreAllMocks());

const locale = () => MESSAGES[localStorage.getItem("stratum.locale") === "ja" ? "ja" : "en"];
const dialog = () => within(screen.getByRole("dialog"));
const consent = () => dialog().getByRole<HTMLInputElement>("checkbox", { name: locale().transfer.overwrite });
const path = () => dialog().getByRole<HTMLInputElement>("textbox", { name: locale().transfer.saveTo });
const status = () => dialog().getByRole("status").textContent;
const submit = () => dialog().getByRole("button", { name: locale().transfer.export });
/** The path, redaction and force arguments of every export so far. */
const requests = () => vi.mocked(api.exportDataset).mock.calls.map(([, ...rest]) => rest);

async function open() {
  const user = userEvent.setup();
  render(
    <ApiContext value={api}>
      <App />
    </ApiContext>,
  );
  await screen.findByRole("heading", { level: 1 });
  await show(user);
  return user;
}
async function show(user: ReturnType<typeof userEvent.setup>) {
  await user.keyboard("{Meta>}k{/Meta}");
  await user.click(screen.getByRole("option", { name: locale().palette.exportTrajectories }));
}

it("exports redacted and without replacing by default", async () => {
  const user = await open();
  expect(consent().checked).toBe(false);
  expect(document.getElementById(consent().getAttribute("aria-describedby")!)?.textContent).toMatch(/one export.*index and CLI access files.*refused either way/);
  await user.click(submit());
  expect(requests()).toEqual([[DEFAULT_PATH, true, false]]);
  expect(status()).toBe(`Exported 1 trajectory to ${DEFAULT_PATH}.`);
  expect(path().getAttribute("aria-invalid")).toBe("false");
});

it("replaces only for the one export it was chosen for", async () => {
  const user = await open();
  await user.click(consent());
  await user.click(submit());
  expect(consent().checked).toBe(false);
  await user.click(submit());
  expect(requests()).toEqual([[DEFAULT_PATH, true, true], [DEFAULT_PATH, true, false]]);
});

it("withdraws consent when the export fails, the path changes or the form closes", async () => {
  const user = await open();
  vi.mocked(api.exportDataset).mockRejectedValueOnce("Disk full.");
  await user.click(consent());
  await user.click(submit());
  expect([status(), consent().checked]).toEqual(["Disk full.", false]);

  await user.click(consent());
  await user.type(path(), "2");
  expect(consent().checked).toBe(false);

  await user.click(consent());
  await user.click(dialog().getByRole("tab", { name: "Import" }));
  await user.click(dialog().getByRole("tab", { name: "Export" }));
  expect(consent().checked).toBe(false);

  await user.click(consent());
  await user.click(dialog().getByRole("button", { name: "Close" }));
  await show(user);
  expect(consent().checked).toBe(false);
  expect(requests()).toEqual([[DEFAULT_PATH, true, true]]);
});

it("cannot take consent for the next export while one is running", async () => {
  let finish = (_: ExportReport) => {};
  vi.mocked(api.exportDataset).mockImplementationOnce(() => new Promise((resolve) => (finish = resolve)));
  const user = await open();
  await user.click(submit());
  expect(consent().disabled).toBe(true);
  await user.click(consent());
  await act(async () => finish({ exported: 1, output_path: DEFAULT_PATH }));
  expect([consent().disabled, consent().checked]).toEqual([false, false]);
});

it.each(["en", "ja"] as const)("explains an existing file and waits for the user to choose: %s", async (language) => {
  localStorage.setItem("stratum.locale", language);
  const t = MESSAGES[language].transfer;
  const user = await open();
  vi.mocked(api.exportDataset).mockRejectedValueOnce(EXISTS);
  await user.click(submit());
  expect(requests()).toEqual([[DEFAULT_PATH, true, false]]);
  expect(status()).toBe(t.outputExists(DEFAULT_PATH));
  expect(status()).toContain(t.overwrite);
  expect(status()).not.toContain("--force");
  expect(consent().checked).toBe(false);
  expect(path().getAttribute("aria-invalid")).toBe("true");
  expect(document.getElementById(path().getAttribute("aria-describedby")!)).toBe(dialog().getByRole("status"));

  await user.click(consent());
  await user.click(submit());
  expect(requests()).toEqual([[DEFAULT_PATH, true, false], [DEFAULT_PATH, true, true]]);
  expect(status()).toBe(t.exported(1, DEFAULT_PATH));
});

it.each([
  ["en", PROTECTED],
  ["en", "Unsafe export path"],
  ["en", "Unsafe dataset path"],
  ["en", "Expected a local drive path"],
  ["ja", PROTECTED],
  ["ja", "Unsafe export path"],
  ["ja", "Unsafe dataset path"],
  ["ja", "Expected a local drive path"],
] as const)("says that consent does not open a refused path: %s, %s", async (language, error) => {
  localStorage.setItem("stratum.locale", language);
  const user = await open();
  vi.mocked(api.exportDataset).mockRejectedValueOnce(error);
  await user.click(consent());
  await user.click(submit());
  expect(requests()).toEqual([[DEFAULT_PATH, true, true]]);
  expect(status()).toBe(MESSAGES[language].transfer.pathRefused(error));
  expect(consent().checked).toBe(false);
  expect(path().getAttribute("aria-invalid")).toBe("true");
  expect(document.getElementById(path().getAttribute("aria-describedby")!)).toBe(dialog().getByRole("status"));

  await user.type(path(), " ");
  expect([status(), path().getAttribute("aria-invalid"), path().getAttribute("aria-describedby")]).toEqual(["", "false", null]);
});

it("replaces exactly the path on screen, including the spaces around it", async () => {
  const spaced = " /tmp/report.jsonl ";
  const user = await open();
  vi.mocked(api.exportDataset).mockRejectedValueOnce(EXISTS);
  await user.clear(path());
  await user.type(path(), spaced);
  await user.click(submit());
  expect(status()).toBe(MESSAGES.en.transfer.outputExists(spaced));
  expect(path().getAttribute("aria-invalid")).toBe("true");
  await user.click(consent());
  await user.click(submit());
  expect(requests()).toEqual([[spaced, true, false], [spaced, true, true]]);
});

it.each([EXISTS, PROTECTED])("does not hold a late refusal against a path entered since: %s", async (error) => {
  let fail = (_: unknown) => {};
  vi.mocked(api.exportDataset).mockImplementationOnce(() => new Promise((_, reject) => (fail = reject)));
  const user = await open();
  await user.click(submit());
  await user.type(path(), "2");
  await act(async () => fail(error));
  expect([status(), path().getAttribute("aria-invalid"), consent().checked]).toEqual(["", "false", false]);
  expect(requests()).toEqual([[DEFAULT_PATH, true, false]]);
});

it("reads in Japanese", async () => {
  localStorage.setItem("stratum.locale", "ja");
  await open();
  const box = dialog().getByRole<HTMLInputElement>("checkbox", { name: "同名のファイルがあれば上書きする" });
  expect(box.checked).toBe(false);
  expect(document.getElementById(box.getAttribute("aria-describedby")!)?.textContent).toMatch(/1回.*索引や CLI アクセスのファイル.*選択にかかわらず/);
});
