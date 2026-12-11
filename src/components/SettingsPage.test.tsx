import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import SettingsPage from './SettingsPage';
import { useI18n } from '../hooks/useI18n';
import { useUIStore } from '../stores/useUIStore';
import en from '../locales/en.json';
import zh from '../locales/zh.json';
import { normalizeGeneralSettings, useGeneralSettingsStore } from '../stores/useGeneralSettingsStore';
import { useChatStore } from '../stores/useChatStore';

vi.unmock('../platform/native');
vi.mock('../services/bridgeConnection', async original => ({ ...(await original<object>()), waitForApiReady: async () => {} }));

vi.mock('../api', () => ({
  getUserUsage: vi.fn(async () => ({})),
  getSessions: vi.fn(async () => ({ sessions: [] })),
  getProviderModels: vi.fn(async () => []),
  getSkills: vi.fn(async () => ({ skills: [] })),
  getGithubStatus: vi.fn(async () => ({ connected: false })),
}));
vi.mock('./ProviderSettings', () => ({ default: () => null }));
vi.mock('./ShellSettings', () => ({ default: () => null }));
vi.mock('./McpSettingsPage', () => ({ default: () => <h2>MCP Servers</h2> }));
vi.mock('./ServicesSettings', () => ({ default: () => <p>Services content</p> }));

function OtherLanguageConsumer() {
  const { t } = useI18n();
  return <p data-testid="other-consumer">{t('common.newChat')}</p>;
}

async function renderSettings() {
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(
      <MemoryRouter>
        <SettingsPage />
        <OtherLanguageConsumer />
      </MemoryRouter>,
    );
  });
  return view;
}

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem('user_mode', 'selfhosted');
  useUIStore.getState().setLanguage('en');
  useGeneralSettingsStore.setState({ ...normalizeGeneralSettings({}), saveError: '' });
});

afterEach(() => {
  delete (window as any).__TAURI_INTERNALS__;
  vi.restoreAllMocks();
});

describe('general preferences', () => {
  it('manages all four customization sections inside settings and filters plugin categories', async () => {
    await renderSettings();
    expect(screen.queryByRole('button', { name: en.settings.mcpServers })).not.toBeInTheDocument();
    await act(async () => fireEvent.click(screen.getByRole('button', { name: en.customize.title })));
    const nav = within(screen.getByRole('navigation', { name: en.customize.title }));
    fireEvent.click(nav.getByRole('button', { name: en.customize.plugins }));
    expect(screen.getAllByRole('article')).toHaveLength(6);
    fireEvent.change(screen.getByRole('searchbox', { name: en.customize.searchPlugins }), { target: { value: 'formatting' } });
    expect(screen.getAllByRole('article')).toHaveLength(1);
    expect(screen.getByRole('heading', { name: 'Code Tools' })).toBeInTheDocument();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'no-such-category' } });
    expect(screen.getByRole('status')).toHaveTextContent(en.customize.noPluginsFound);
    fireEvent.click(nav.getByRole('button', { name: 'MCP' }));
    expect(screen.getByRole('heading', { name: 'MCP Servers' })).toBeInTheDocument();
    fireEvent.click(nav.getByRole('button', { name: en.customize.connectors }));
    expect(screen.getByText(en.customize.notConnectedGithub)).toBeInTheDocument();
    await act(async () => fireEvent.click(nav.getByRole('button', { name: en.customize.skills })));
    expect(screen.getByText(en.customize.noSkillsFound)).toBeInTheDocument();
    const customizeBack = screen.getAllByRole('button', { name: en.customize.title }).find(button => button.getAttribute('aria-current') !== 'page')!;
    fireEvent.click(customizeBack);
    fireEvent.click(customizeBack);
    expect(screen.getByRole('spinbutton', { name: 'Font size' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: en.settings.general }));
    expect(screen.queryByRole('navigation', { name: en.customize.title })).not.toBeInTheDocument();
    expect(screen.getByRole('spinbutton', { name: 'Font size' })).toBeInTheDocument();
  });

  it('lists scheduled tasks from the Bridge in a browser and opens the editor', async () => {
    expect((window as any).__TAURI_INTERNALS__).toBeUndefined();
    const fetch = vi.spyOn(globalThis, 'fetch').mockResolvedValue(Response.json([
      { id: '1', name: 'Weekday report', cron_expression: '0 9 * * 1-5', task_type: 'report', task_config: 'Summarize the day', is_enabled: true },
    ]));
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: en.tasks.title }));
    expect(await screen.findByText('Weekday report')).toBeVisible();
    expect(fetch).toHaveBeenCalledWith(expect.stringMatching(/\/api\/scheduled-tasks$/), expect.objectContaining({ method: 'GET' }));
    fireEvent.click(screen.getByRole('button', { name: en.sidebar.edit }));
    expect(screen.getByRole('heading', { name: en.tasks.editTask })).toBeVisible();
    expect(screen.getByDisplayValue('Weekday report')).toBeVisible();
  });

  it.each(['Web', 'Desktop'])('opens saved run history and shows new output after Execute now on %s', async platform => {
    const tasks = [{ id: '1', name: 'Check', task_type: 'system', cron_expression: '* * * * *', task_config: 'echo check', is_enabled: true }];
    const started = '2026-12-10T21:30:59+00:00';
    const output = 'manual-check '.repeat(90) + 'end-of-output';
    let executed = false;
    const runs = () => executed ? [
      { id: '2', started_at: started, status: 'success', duration_ms: 17, output },
      { id: '1', started_at: started, status: 'failed', duration_ms: 0, error_message: 'Previous failure' },
    ] : [];
    if (platform === 'Desktop') {
      (window as any).__TAURI_INTERNALS__ = { invoke };
      vi.mocked(invoke).mockImplementation(async (cmd, args) => {
        if (cmd === 'list_scheduled_tasks') return tasks;
        if (cmd === 'execute_task_now' && (args as any).taskId === '1') { executed = true; return 'executed'; }
        if (cmd === 'get_task_runs' && (args as any).taskId === '1') return runs();
        throw new Error(String(cmd));
      });
    } else {
      vi.spyOn(globalThis, 'fetch').mockImplementation(async (url, init) => {
        if (String(url).endsWith('/api/scheduled-tasks')) return Response.json(tasks);
        if (String(url).endsWith('/1/run') && init?.method === 'POST') { executed = true; return Response.json('executed'); }
        if (String(url).endsWith('/1/runs')) return Response.json(runs());
        throw new Error(String(url));
      });
    }
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: en.tasks.title }));
    await screen.findByText('Check');
    fireEvent.click(screen.getByRole('button', { name: 'Run history' }));
    const empty = within(await screen.findByRole('dialog', { name: 'Run history' }));
    expect(await empty.findByText(en.tasks.notRun)).toBeVisible();
    fireEvent.click(empty.getByRole('button', { name: en.common.close }));
    fireEvent.click(screen.getByRole('button', { name: en.tasks.execute }));
    const history = within(await screen.findByRole('dialog', { name: 'Run history' }));
    expect(await history.findByText(en.toolPanel.statusDone)).toBeVisible();
    expect(history.getByText(en.toolPanel.statusError)).toBeVisible();
    expect(history.getByText('Previous failure')).toBeVisible();
    expect(history.getAllByText(new Date(started).toLocaleString('en-US'))).toHaveLength(2);
    expect(history.getByText('17 ms')).toBeVisible();
    expect(history.getByText('0 ms')).toBeVisible();
    expect(history.queryByText(/end-of-output/)).not.toBeInTheDocument();
    fireEvent.click(history.getByRole('button', { name: en.sidebar.showMore }));
    expect(history.getByText(/end-of-output/)).toHaveTextContent(output);
    fireEvent.click(history.getByRole('button', { name: en.sidebar.showLess }));
    expect(history.queryByText(/end-of-output/)).not.toBeInTheDocument();
  });

  it.each(['invalid cron', 'refused type'])('retains the draft and reports %s inside the editor until a successful retry', async failure => {
    const edit = failure === 'invalid cron';
    const task = { id: 't', name: 'Morning check', cron_expression: '* * * * *', task_type: 'system', task_config: 'echo check', is_enabled: true };
    const alert = vi.spyOn(window, 'alert').mockImplementation(() => {});
    let saves = 0;
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (_url, init) => {
      if (init?.method === 'GET') return Response.json(edit ? [task] : []);
      if (++saves === 1) return Response.json({ error: failure }, { status: edit ? 400 : 403 });
      return Response.json(edit ? null : task);
    });
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: en.tasks.title }));
    fireEvent.click(await screen.findByRole('button', { name: edit ? en.sidebar.edit : en.tasks.newTask }));
    const field = (placeholder: string) => screen.getByPlaceholderText(placeholder);
    const fill = (el: HTMLElement, value: string) => fireEvent.change(el, { target: { value } });
    fill(field(en.tasks.namePlaceholder), 'Draft name');
    fill(field(en.tasks.descriptionPlaceholder), 'Notes');
    fill(field(en.tasks.cronPlaceholder), edit ? '61 * * * *' : '* * * * *');
    fill(screen.getByRole('combobox'), 'system');
    fill(field(en.tasks.configPlaceholder), 'echo draft');
    fill(field(en.tasks.conversationPlaceholder), 'conversation-1');
    const submit = screen.getByRole('button', { name: edit ? en.tasks.saveChanges : en.tasks.create });
    await act(async () => fireEvent.click(submit));
    expect(field(en.tasks.namePlaceholder)).toHaveValue('Draft name');
    expect(field(en.tasks.descriptionPlaceholder)).toHaveValue('Notes');
    expect(field(en.tasks.cronPlaceholder)).toHaveValue(edit ? '61 * * * *' : '* * * * *');
    expect(screen.getByRole('combobox')).toHaveValue('system');
    expect(field(en.tasks.configPlaceholder)).toHaveValue('echo draft');
    expect(field(en.tasks.conversationPlaceholder)).toHaveValue('conversation-1');
    expect(within(screen.getByRole('dialog')).getByRole('alert')).toHaveTextContent(failure);
    expect(alert).not.toHaveBeenCalled();
    if (edit) fill(field(en.tasks.cronPlaceholder), '*/5 * * * *');
    else fill(screen.getByRole('combobox'), 'prompt');
    await act(async () => fireEvent.click(submit));
    expect(saves).toBe(2);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: en.tasks.newTask }));
    expect(field(en.tasks.namePlaceholder)).toHaveValue('');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('opens services and team from its navigation item', async () => {
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: en.services.nav }));
    expect(screen.getByRole('heading', { name: en.services.nav })).toBeInTheDocument();
    expect(screen.getByText('Services content')).toBeInTheDocument();
  });

  it('opens and closes the task editor from the tasks tab', async () => {
    (window as any).__TAURI_INTERNALS__ = {};
    vi.mocked(invoke).mockResolvedValueOnce([]);
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: en.tasks.title }));
    fireEvent.click(await screen.findByRole('button', { name: en.tasks.newTask }));
    expect(screen.getByRole('heading', { name: en.tasks.newScheduledTask })).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: en.common.cancel }));
    expect(screen.queryByRole('heading', { name: en.tasks.newScheduledTask })).not.toBeInTheDocument();
  });

  it('places Account first and About after the other navigation items', async () => {
    await renderSettings();
    const account = screen.getByRole('button', { name: en.settings.account });
    const about = screen.getByRole('button', { name: en.settings.about });
    const general = screen.getByRole('button', { name: en.settings.general });
    expect(account.compareDocumentPosition(about) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(general.compareDocumentPosition(about) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.getByRole('button', { name: en.tasks.title }).compareDocumentPosition(about) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(screen.queryByRole('heading', { name: en.settings.personalInfo })).not.toBeInTheDocument();
    const fontSize = screen.getByText(en.general.fontSize);
    const chatFont = screen.getByRole('heading', { name: en.settings.chatFont });
    expect(fontSize.compareDocumentPosition(chatFont) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(chatFont.compareDocumentPosition(screen.getByText(en.general.workDetails)) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    fireEvent.click(account);
    expect(screen.getByRole('heading', { name: en.settings.personalInfo })).toBeInTheDocument();
    expect(screen.getByRole('heading', { name: en.settings.userMode })).toBeInTheDocument();
    expect(screen.queryByRole('spinbutton', { name: 'Font size' })).not.toBeInTheDocument();
    fireEvent.click(about);
    expect(screen.getByText('v3.1.0')).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: en.settings.personalInfo })).not.toBeInTheDocument();
  });

  it('persists independent mode details and Queue / Steer across remounts', async () => {
    const view = await renderSettings();
    const details = screen.getByRole('combobox', { name: 'Chat · Work details' });
    expect(details).toHaveValue('compact');
    expect(screen.getByRole('combobox', { name: 'Work · Work details' })).toHaveValue('standard');
    expect(screen.getByRole('combobox', { name: 'Study · Work details' })).toHaveValue('standard');
    expect(screen.getByRole('combobox', { name: 'Code · Work details' })).toHaveValue('detailed');
    expect(Array.from(details.querySelectorAll('option')).map(option => option.textContent)).toEqual(['Compact', 'Standard', 'Detailed', 'Verbose']);
    fireEvent.change(details, { target: { value: 'verbose' } });
    fireEvent.change(screen.getByRole('combobox', { name: 'Code · Work details' }), { target: { value: 'compact' } });
    fireEvent.change(screen.getByRole('combobox', { name: 'Send behavior while busy' }), { target: { value: 'steer' } });
    expect(JSON.parse(localStorage.getItem('general_settings')!)).toMatchObject({ workDetailsByMode: { chat: 'verbose', work: 'standard', study: 'standard', code: 'compact' }, busySendBehavior: 'steer' });
    view.unmount();
    await renderSettings();
    expect(screen.getByRole('combobox', { name: 'Chat · Work details' })).toHaveValue('verbose');
    expect(screen.getByRole('combobox', { name: 'Code · Work details' })).toHaveValue('compact');
    expect(screen.getByRole('combobox', { name: 'Work · Work details' })).toHaveValue('standard');
    expect(screen.getByRole('combobox', { name: 'Study · Work details' })).toHaveValue('standard');
    expect(screen.getByRole('combobox', { name: 'Send behavior while busy' })).toHaveValue('steer');
  });

  it('toggles usage independently for all modes and preserves choices across remounts', async () => {
    const view = await renderSettings();
    for (const mode of ['Chat', 'Work', 'Study', 'Code']) {
      expect(screen.getByRole('switch', { name: `${mode} · Usage statistics` })).toHaveAttribute('aria-checked', mode === 'Code' ? 'true' : 'false');
    }
    fireEvent.click(screen.getByRole('switch', { name: 'Work · Usage statistics' }));
    fireEvent.click(screen.getByRole('switch', { name: 'Code · Usage statistics' }));
    expect(JSON.parse(localStorage.getItem('general_settings')!)).toMatchObject({ showUsageByMode: { chat: false, work: true, study: false, code: false } });
    view.unmount();
    await renderSettings();
    for (const mode of ['Chat', 'Work', 'Study', 'Code']) {
      expect(screen.getByRole('switch', { name: `${mode} · Usage statistics` })).toHaveAttribute('aria-checked', mode === 'Work' ? 'true' : 'false');
    }
  });

  it('changes the default permission without modifying an active session', async () => {
    useChatStore.getState().setPermissionMode('ask_permissions');
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: /^Auto permissions/ }));
    fireEvent.click(screen.getByRole('button', { name: /^Accept edits/ }));
    fireEvent.click(screen.getByRole('button', { name: /^Accept edits/ }));
    fireEvent.click(screen.getByRole('button', { name: /^Plan mode/ }));
    expect(useGeneralSettingsStore.getState().defaultPermissionMode).toBe('plan_mode');
    expect(useChatStore.getState().permissionMode).toBe('ask_permissions');
  });

  it('applies appearance and conversation size immediately and clamps invalid sizes', async () => {
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: 'Dark' }));
    expect(document.documentElement).toHaveClass('dark');
    const font = screen.getByRole('spinbutton', { name: 'Font size' });
    fireEvent.change(font, { target: { value: '18' } });
    expect(document.documentElement.style.getPropertyValue('--conversation-font-size')).toBe('18px');
    fireEvent.change(font, { target: { value: '100' } });
    fireEvent.blur(font);
    expect(font).toHaveValue(32);
    fireEvent.click(screen.getByRole('switch', { name: 'Show coding view' }));
    expect(useGeneralSettingsStore.getState().showCodingView).toBe(false);
  });

  it('edits input shortcuts without allowing send and newline to conflict', async () => {
    await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: 'Edit shortcuts' }));
    const controls = screen.getByRole('dialog', { name: 'Keyboard shortcuts' }).querySelectorAll('select');
    fireEvent.change(controls[0], { target: { value: 'ctrl_enter' } });
    fireEvent.change(controls[1], { target: { value: 'enter' } });
    expect(localStorage.getItem('sendKey')).toBe('ctrl_enter');
    expect(localStorage.getItem('newlineKey')).toBe('enter');
    fireEvent.change(controls[0], { target: { value: 'enter' } });
    expect(localStorage.getItem('newlineKey')).toBe('shift_enter');
  });
});

describe('settings interface language', () => {
  it('displays the active application language instead of a separate local preference', async () => {
    localStorage.setItem('language', 'zh');
    await renderSettings();

    expect(screen.getByRole('button', { name: /^Interface Language/ })).toHaveTextContent('English (United States)');
    expect(screen.getByRole('heading', { name: en.settings.title })).toBeInTheDocument();
  });

  it('updates translations across consumers immediately, persists the choice, and supports switching back', async () => {
    const view = await renderSettings();
    fireEvent.click(screen.getByRole('button', { name: /^Interface Language/ }));
    fireEvent.click(screen.getByRole('button', { name: /简体中文（中国大陆）/ }));

    expect(screen.getByRole('heading', { name: zh.settings.title })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /^界面语言/ })).toHaveTextContent('简体中文（中国大陆）');
    expect(screen.getByTestId('other-consumer')).toHaveTextContent(zh.common.newChat);
    expect(localStorage.getItem('app_language')).toBe('zh');
    expect(document.documentElement.lang).toBe('zh-CN');

    view.unmount();
    await renderSettings();
    expect(screen.getByRole('button', { name: /^界面语言/ })).toHaveTextContent('简体中文（中国大陆）');

    fireEvent.click(screen.getByRole('button', { name: /^界面语言/ }));
    fireEvent.click(screen.getByRole('button', { name: /English \(United States\)/ }));
    expect(screen.getByRole('heading', { name: en.settings.title })).toBeInTheDocument();
    expect(screen.getByTestId('other-consumer')).toHaveTextContent(en.common.newChat);
    expect(localStorage.getItem('app_language')).toBe('en');
    expect(document.documentElement.lang).toBe('en-US');
  });
});
