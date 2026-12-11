import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import ToolPermissionPrompt from './ToolPermissionPrompt';

describe('tool permission prompt', () => {
  const request = { request_id: 'r', tool_use_id: 't', tool_name: 'Bash', input: { command: 'cd repo && npm test', description: 'Run tests' }, allow_session: true };
  const http = { ...request, tool_name: 'WebFetchHttp', input: { origin: 'http://localhost:8080', url: 'http://localhost:8080/docs', local: true, reason: '<b>certificate mismatch</b>' } };
  it.each([
    ['Allow once', 'http_once'], ['Allow for this session', 'http_session'],
    ['Allow for this project', 'http_project'], ['Allow across projects for this user', 'http_user'],
    ['Deny', 'deny'], ['Cancel turn', 'cancel'],
  ])('routes the HTTP decision %s without a generic approval', async (name, choice) => {
    const respond = vi.fn().mockResolvedValue(undefined);
    const cancel = vi.fn().mockResolvedValue(undefined);
    render(<ToolPermissionPrompt request={http} onRespond={respond} onCancel={cancel} />);
    expect(screen.getByText(http.input.origin)).toBeVisible();
    expect(screen.getByText(`Requested URL: ${http.input.url}`)).toBeVisible();
    expect(screen.getByText(/local or private network access within the scope you choose/)).toBeVisible();
    expect(screen.getByText(`HTTPS upgrade failed: ${http.input.reason}`)).toBeVisible();
    expect(screen.queryByRole('button', { name: 'Allow' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name }));
    await waitFor(() => expect(screen.getByRole('button', { name })).toBeEnabled());
    if (choice === 'cancel') {
      expect(cancel).toHaveBeenCalledOnce();
      expect(respond).not.toHaveBeenCalled();
    } else {
      expect(respond.mock.calls).toEqual([[choice]]);
      expect(cancel).not.toHaveBeenCalled();
    }
  });
  it('routes consecutive URL approvals for one tool use to their own requests', async () => {
    const first = vi.fn().mockResolvedValue(undefined);
    const next = vi.fn().mockResolvedValue(undefined);
    const view = render(<ToolPermissionPrompt request={http} onRespond={first} />);
    fireEvent.click(screen.getByRole('button', { name: 'Allow once' }));
    await waitFor(() => expect(screen.getByRole('button', { name: 'Deny' })).toBeEnabled());
    const url = `${http.input.origin}/second`;
    view.rerender(<ToolPermissionPrompt request={{ ...http, request_id: 'second', input: { ...http.input, url } }} onRespond={next} />);
    expect(screen.getByText(`Requested URL: ${url}`)).toBeVisible();
    expect(screen.queryByText(`Requested URL: ${http.input.url}`)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Deny' }));
    await waitFor(() => expect(next.mock.calls).toEqual([['deny']]));
    expect(first.mock.calls).toEqual([['http_once']]);
  });
  it('does not warn about private access or an upgrade error for public HTTP without a reason', () => {
    render(<ToolPermissionPrompt request={{ ...http, input: { origin: 'http://example.com', url: 'http://example.com/', local: false } }} onRespond={vi.fn()} />);
    expect(screen.queryByText(/local or private network|HTTPS upgrade failed/)).toBeNull();
  });
  it('shows a readable compound command and sends a session choice', async () => {
    const respond = vi.fn().mockResolvedValue(undefined);
    render(<ToolPermissionPrompt request={request} onRespond={respond} />);
    expect(screen.getByText(request.input.command)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Allow for Session' }));
    await waitFor(() => expect(respond).toHaveBeenCalledWith('allow_session'));
  });
  it.each([{ ...request, allow_session: false }, { ...request, tool_name: 'Write' }])('does not offer a session grant when unavailable', current => {
    render(<ToolPermissionPrompt request={current} onRespond={vi.fn()} />);
    expect(screen.queryByRole('button', { name: 'Allow for Session' })).toBeNull();
  });
  it('shows ToolScript provenance without changing the reviewed tool input or choices', async () => {
    const respond = vi.fn().mockResolvedValue(undefined);
    render(<ToolPermissionPrompt request={{ ...request, toolscript: { parent_tool_use_id: 'inv-parent', task_id: 'job' } }} onRespond={respond} />);
    expect(screen.getByText('From ToolScript (parent inv-parent)')).toBeInTheDocument();
    expect(screen.getByText(request.input.command)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Allow' }));
    await waitFor(() => expect(respond).toHaveBeenCalledWith('allow'));
  });
  it('shows Python code, environment, working directory and save target', () => {
    const python = {
      request_id: 'r', tool_use_id: 't', tool_name: 'Python',
      input: {
        code: 'import os\nprint(os.getcwd())',
        description: 'Inspect cwd',
        env: { DCL_TEST: 'visible' },
        cwd: 'src',
        interpreter: '/opt/python',
        save_name: 'python/script/001.py',
      },
      allow_session: true,
    };
    render(<ToolPermissionPrompt request={python} workspace="/repo" onRespond={vi.fn()} />);
    expect(screen.getByText('Python code')).toBeInTheDocument();
    expect(screen.getByText(/import os/)).toBeInTheDocument();
    expect(screen.getByText('Interpreter:')).toBeInTheDocument();
    expect(screen.getByText('/opt/python')).toBeInTheDocument();
    expect(screen.getByText('Working directory:')).toBeInTheDocument();
    expect(screen.getByText('src')).toBeInTheDocument();
    expect(screen.getByText('DCL_TEST=visible')).toBeInTheDocument();
    expect(screen.getByText('/repo/temp/python/script/001.py')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Allow for Session' })).toBeNull();
  });
  it('keeps the prompt with an error after a rejected response', async () => {
    render(<ToolPermissionPrompt request={request} onRespond={vi.fn().mockRejectedValue(new Error('Request expired'))} />);
    fireEvent.click(screen.getByRole('button', { name: 'Allow' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Request expired');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Allow' })).toBeEnabled();
  });
  it('cancels the turn without granting or denying the tool while cancellation settles', async () => {
    const respond = vi.fn();
    let finish!: () => void;
    const cancel = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
    render(<ToolPermissionPrompt request={request} onRespond={respond} onCancel={cancel} />);
    fireEvent.click(screen.getByRole('button', { name: 'Cancel turn' }));
    expect(cancel).toHaveBeenCalledOnce();
    expect(respond).not.toHaveBeenCalled();
    expect(screen.getByRole('button', { name: 'Allow' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Deny' })).toBeDisabled();
    finish();
    await waitFor(() => expect(screen.getByRole('button', { name: 'Cancel turn' })).toBeEnabled());
  });
  it('retains the pending prompt if turn cancellation fails', async () => {
    render(<ToolPermissionPrompt request={request} onRespond={vi.fn()} onCancel={vi.fn().mockRejectedValue(new Error('Stop failed'))} />);
    fireEvent.click(screen.getByRole('button', { name: 'Cancel turn' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Stop failed');
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Allow' })).toBeEnabled();
  });
});
