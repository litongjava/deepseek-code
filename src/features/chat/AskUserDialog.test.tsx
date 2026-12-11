import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { answerUserQuestion } from '../../api';
import { useToolStore } from '../../stores/useToolStore';
import AskUserDialog from './AskUserDialog';

vi.mock('../../api', () => ({ answerUserQuestion: vi.fn() }));

function open(multiSelect?: boolean) {
  useToolStore.getState().setAskUserDialog({
    request_id: 'request', tool_use_id: 'tool', answers: {},
    questions: [{ question: 'Which?', options: ['A', 'B', 'C'].map(label => ({ label })), multiSelect }],
  });
  render(<AskUserDialog sessionId="session" />);
  return userEvent.setup();
}

function expectAnswer(answer: string) {
  expect(answerUserQuestion).toHaveBeenCalledExactlyOnceWith('session', 'request', 'tool', { 'Which?': answer });
  expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
}

afterEach(() => { vi.clearAllMocks(); useToolStore.getState().setAskUserDialog(null); });

describe('AskUserDialog', () => {
  it('toggles with Space and Enter and submits A, C in option order', async () => {
    const user = open(true);
    expect(screen.getByText('Select all that apply')).toBeVisible();
    await user.click(screen.getByRole('checkbox', { name: 'C' }));
    const a = screen.getByRole('checkbox', { name: 'A' });
    a.focus();
    await user.keyboard('[Space]');
    expect(a).toBeChecked();
    await user.keyboard('{Enter}');
    expect(a).not.toBeChecked();
    await user.keyboard('{Enter}');
    await user.click(screen.getByRole('button', { name: 'Submit' }));
    expectAnswer('A, C');
  });

  it('appends trimmed other text to the picks', async () => {
    const user = open(true);
    await user.click(screen.getByRole('checkbox', { name: 'A' }));
    await user.type(screen.getByRole('textbox', { name: 'Other (optional)' }), '  also D  {Enter}');
    expectAnswer('A, also D');
  });

  it('submits the CLI no-choices text after deselecting the last option', async () => {
    const user = open(true);
    const c = screen.getByRole('checkbox', { name: 'C' });
    await user.click(c);
    await user.click(c);
    await user.type(screen.getByRole('textbox'), '  ');
    await user.click(screen.getByRole('button', { name: 'Submit' }));
    expectAnswer('The user submitted no choices.');
  });

  it('keeps only the last click for a single-select question', async () => {
    const user = open();
    expect(screen.queryByRole('checkbox')).not.toBeInTheDocument();
    expect(screen.queryByRole('textbox')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'A' }));
    await user.click(screen.getByRole('button', { name: 'C' }));
    await user.click(screen.getByRole('button', { name: 'Submit' }));
    expectAnswer('C');
  });
});
