import { render, screen } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import { useUIStore } from '../stores/useUIStore';
import type { TaskInfo } from '../utils/tauriAPI';
import TaskRow from './TaskRow';

const task: TaskInfo = {
  id: 't', name: 'Daily check', description: null, cron_expression: '* * * * *',
  task_type: 'system', task_config: 'echo manual-check', conversation_id: null,
  is_enabled: true, last_run_at: null, last_run_status: null, last_run_output: null,
  next_run_at: '2026-12-11T09:07:00+00:00', created_at: '', updated_at: '',
};
const actions = { onToggle: vi.fn(), onExecute: vi.fn(), onDelete: vi.fn(), onEdit: vi.fn(), onHistory: vi.fn() };

beforeEach(() => useUIStore.getState().setLanguage('en'));

it.each([
  ['system', 'echo manual-check', 'echo manual-check'],
  ['system', '{"command":"echo hello"}', 'echo hello'],
  ['prompt', '{"model":"test","prompt":"Summarize today"}', 'Summarize today'],
  ['webhook', '{"payload":"not a URL","url":"https://example.test/job"}', 'https://example.test/job'],
])('previews the %s configuration in the row: %s', (task_type, task_config, preview) => {
  render(<TaskRow task={{ ...task, task_type, task_config }} {...actions} />);
  expect(screen.getByText(preview)).toHaveClass('truncate');
});

it('shows the next run in local time, but not a stale time for a disabled task', () => {
  const { rerender } = render(<TaskRow task={task} {...actions} />);
  const local = new Date(task.next_run_at!).toLocaleString('en-US', { dateStyle: 'short', timeStyle: 'short' });
  expect(screen.getByText(`Next run: ${local}`)).toBeVisible();
  rerender(<TaskRow task={{ ...task, is_enabled: false }} {...actions} />);
  expect(screen.getByText('Next run: —')).toBeVisible();
});
