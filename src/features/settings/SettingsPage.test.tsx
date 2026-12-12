// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import * as api from "../../api/tauriCommands";
import { SettingsPage } from "./SettingsPage";

vi.mock("../../api/tauriCommands", () => ({
  getAppBuildInfo: vi.fn(), getDiagnosticsSettings: vi.fn(), getPipelineSettings: vi.fn(), listLlmProfiles: vi.fn(),
  runEnvironmentPreflight: vi.fn(), saveDiagnosticsSettings: vi.fn(), savePipelineSettings: vi.fn(),
  saveLlmProfile: vi.fn(), testLlmProfile: vi.fn(), startChatGptLogin: vi.fn(), getChatGptLoginState: vi.fn(),
  cancelChatGptLogin: vi.fn(), listChatGptModels: vi.fn(), disconnectChatGpt: vi.fn(), openChatGptUsage: vi.fn()
}));
vi.mock("./ReviewOperatorSettings", () => ({ ReviewOperatorSettings: () => null }));
vi.mock("./appSettings", () => ({ useAppSettings: () => [{ cloudTokenBudget: 300000, developerMode: false }, vi.fn()] }));
vi.mock("../../api/desktopDialogs", () => ({ chooseExportDirectory: vi.fn() }));

const legacy = { profileId: "legacy", name: "API", provider: "OpenAiCompatible" as const, baseUrl: "https://example.com/v1", model: "model", temperature: 0, timeoutMs: 240000, forceJson: true, enabled: true, hasApiKey: true };
beforeEach(() => {
  vi.mocked(api.getAppBuildInfo).mockResolvedValue(undefined as never);
  vi.mocked(api.getDiagnosticsSettings).mockResolvedValue({ keepFullProcessArtifacts: false });
  vi.mocked(api.getPipelineSettings).mockResolvedValue({ schemaVersion: "PipelineSettingsV1", pipelineMode: "direct" });
  vi.mocked(api.runEnvironmentPreflight).mockResolvedValue(undefined as never);
  vi.mocked(api.listLlmProfiles).mockResolvedValue([legacy]);
  vi.mocked(api.saveLlmProfile).mockImplementation(async (input) => ({ ...legacy, ...input }));
  vi.mocked(api.testLlmProfile).mockResolvedValue({ ok: true, message: "ok", latencyMs: 1 });
});
afterEach(() => { cleanup(); vi.resetAllMocks(); });

it("keeps legacy default and persists an explicit Responses selection", async () => {
  render(<SettingsPage />);
  await screen.findByDisplayValue("https://example.com/v1");
  expect((screen.getByTestId("settings-protocol") as HTMLSelectElement).value).toBe("chat_completions");
  fireEvent.change(screen.getByTestId("settings-protocol"), { target: { value: "responses" } });
  fireEvent.click(screen.getByTestId("settings-save-test"));
  await waitFor(() => expect(api.testLlmProfile).toHaveBeenCalledWith("legacy"));
  expect(api.saveLlmProfile).toHaveBeenCalledWith(expect.objectContaining({ protocol: "responses", authMode: "api_key", baseUrl: legacy.baseUrl }));
});

it("refreshes after async OAuth completion and tests before enabling the connection", async () => {
  const oauth = { ...legacy, profileId: "oauth", protocol: "responses" as const, authMode: "chatgpt_oauth" as const,
    enabled: false, hasApiKey: false, authReady: true, model: "", baseUrl: "https://chatgpt.com/backend-api/codex", chatgpt: { connected: true, email: "test@example.com" } };
  vi.mocked(api.startChatGptLogin).mockResolvedValue({ attemptId: "attempt", profileId: "oauth" });
  vi.mocked(api.getChatGptLoginState).mockResolvedValue({ state: "done", profileId: "oauth" });
  vi.mocked(api.listChatGptModels).mockResolvedValue([{ slug: "account-model", displayName: "Account model" }]);
  vi.mocked(api.listLlmProfiles).mockResolvedValueOnce([legacy]).mockImplementation(async () => {
    await new Promise((resolve) => setTimeout(resolve, 30));
    return [oauth, legacy];
  });
  vi.mocked(api.saveLlmProfile).mockImplementation(async (input) => ({ ...oauth, ...input }));
  render(<SettingsPage />);
  await screen.findByDisplayValue(legacy.baseUrl);
  fireEvent.change(screen.getByTestId("settings-auth-mode"), { target: { value: "chatgpt_oauth" } });
  fireEvent.click(screen.getByTestId("settings-chatgpt-login"));
  await screen.findByText(/test@example.com/, {}, { timeout: 3000 });
  await waitFor(() => expect((screen.getByTestId("settings-model") as HTMLSelectElement).value).toBe("account-model"));
  expect(screen.queryByTestId("settings-api-key")).toBeNull();
  expect(screen.getByTestId("settings-soft-budget")).toBeTruthy();
  fireEvent.click(screen.getByTestId("settings-save-test"));
  await waitFor(() => expect(api.saveLlmProfile).toHaveBeenCalledTimes(2));
  expect(api.saveLlmProfile).toHaveBeenNthCalledWith(1, expect.objectContaining({ enabled: false, protocol: "responses", authMode: "chatgpt_oauth", baseUrl: "https://chatgpt.com/backend-api/codex", apiKey: undefined }));
  expect(api.saveLlmProfile).toHaveBeenNthCalledWith(2, expect.objectContaining({ enabled: true }));
  expect(api.testLlmProfile).toHaveBeenCalledWith("oauth");
});

it("keeps the active Codex connection visible and skips placeholders when switching to API Key", async () => {
  vi.mocked(api.listLlmProfiles).mockResolvedValue([
    { ...legacy, profileId: "profile-local-placeholder", enabled: false },
    { ...legacy, profileId: "codex", name: "Account", authMode: "chatgpt_oauth", authReady: true }
  ]);
  vi.mocked(api.listChatGptModels).mockResolvedValue([{ slug: "model", displayName: "Model" }]);
  render(<SettingsPage />);
  await screen.findByTestId("settings-chatgpt-login");
  fireEvent.change(screen.getByTestId("settings-auth-mode"), { target: { value: "api_key" } });
  expect(screen.getByText(/当前导入仍使用 Account/)).toBeTruthy();
  expect((screen.getByTestId("settings-base-url") as HTMLInputElement).value).toBe("https://api.openai.com/v1");
});
