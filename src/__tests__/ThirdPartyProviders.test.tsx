import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import { createProvider, getProviders, getThirdPartyProviders, type Provider, type ThirdPartyCatalog, type ThirdPartyProvider } from '../api';
import ProviderSettings from '../components/ProviderSettings';
import { useUIStore } from '../stores/useUIStore';

vi.mock('../api', () => ({ createProvider: vi.fn(), getProviders: vi.fn(), getThirdPartyProviders: vi.fn() }));
const provider: ThirdPartyProvider = {
  id: 'Test.Gateway', name: 'Example Gateway', protocol: 'openai-responses', base_url: 'https://gateway.example/v1', key_env: 'EXAMPLE_KEY',
  models: [{ id: 'm', name: 'Model', context: 128000, max_output: 4096, input_image: true },
    { id: 't', name: 'Text only', context: null, max_output: null, input_image: false }],
};
const catalog: ThirdPartyCatalog = { providers: [provider], fetched_at: 86400, stale: false };
beforeEach(() => {
  useUIStore.setState({ language: 'en' });
  vi.resetAllMocks();
  vi.mocked(getProviders).mockResolvedValue([]);
  vi.mocked(getThirdPartyProviders).mockResolvedValue(catalog);
});

async function picker() {
  const user = userEvent.setup();
  render(<ProviderSettings />);
  await user.click(screen.getByRole('button', { name: 'Add provider' }));
  const toggle = screen.getByRole('button', { name: /Known third-party providers/ });
  expect(toggle).toHaveAttribute('aria-expanded', 'false');
  expect(getThirdPartyProviders).not.toHaveBeenCalled();
  await user.click(toggle);
  return { user, toggle };
}

it('opens on demand, shows loading and a stale date, and ignores a collapsed request', async () => {
  let resolve!: (data: ThirdPartyCatalog) => void;
  vi.mocked(getThirdPartyProviders).mockImplementationOnce(() => new Promise(r => { resolve = r; }))
    .mockResolvedValueOnce({ ...catalog, stale: true });
  const { user, toggle } = await picker();
  expect(getThirdPartyProviders).toHaveBeenCalledWith(false);
  expect(screen.getByRole('status')).toHaveTextContent('Loading');
  await user.click(toggle);
  await user.click(toggle);
  expect(await screen.findByText(/Cached .*1970/)).toBeVisible();
  await act(async () => resolve({ ...catalog, providers: [] }));
  expect(screen.getByRole('button', { name: /Example Gateway.*2 models.*openai-responses.*gateway.example/ })).toBeVisible();
});

it('pages eight rows by buttons and focused arrows, and resets paging when filtering', async () => {
  const providers = Array.from({ length: 321 }, (_, i) => ({ ...provider, id: `id-${i}`, name: `Gateway ${i}`,
    base_url: `https://${i < 10 ? 'match' : 'other'}.example/v1` }));
  vi.mocked(getThirdPartyProviders).mockResolvedValue({ ...catalog, providers });
  const { user } = await picker();
  const list = await screen.findByRole('region', { name: 'Known third-party providers' });
  expect(within(list).getAllByRole('listitem')).toHaveLength(8);
  expect(screen.getByText('Page 1/41')).toBeVisible();
  expect(screen.getByRole('button', { name: 'Previous' })).toBeDisabled();
  await user.click(screen.getByRole('button', { name: 'Next' }));
  expect(screen.getByText('Gateway 8')).toBeVisible();
  await user.click(screen.getByRole('button', { name: 'Previous' }));
  list.focus();
  await user.keyboard('{ArrowRight}{ArrowRight}{ArrowLeft}');
  expect(screen.getByText('Page 2/41')).toBeVisible();
  const search = screen.getByRole('textbox', { name: /Search by provider/ });
  await user.type(search, 'MATCH.');
  await user.keyboard('{ArrowRight}');
  expect(screen.getByText('Page 1/2')).toBeVisible();
  await user.click(screen.getByRole('button', { name: 'Next' }));
  expect(screen.getAllByRole('listitem')).toHaveLength(2);
  expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();
  await user.type(search, 'none');
  expect(screen.getByText('No results found')).toBeVisible();
  expect(screen.getByText('Page 1/1')).toBeVisible();
  expect(getThirdPartyProviders).toHaveBeenCalledTimes(1);
});

it('shows a load error and retries through the refresh route', async () => {
  vi.mocked(getThirdPartyProviders).mockRejectedValueOnce(new Error('offline'));
  const { user } = await picker();
  expect(await screen.findByRole('alert')).toHaveTextContent('offline');
  await user.click(screen.getByRole('button', { name: 'Retry' }));
  expect(getThirdPartyProviders).toHaveBeenLastCalledWith(true);
  expect(await screen.findByText(provider.name)).toBeVisible();
});

it.each([
  ['openai-responses', 'openai'], ['openai-completions', 'openai'],
  ['anthropic-messages', 'anthropic'], ['google-generative-ai', 'gemini'],
] as const)('prefills %s and saves the reviewed models as %s', async (protocol, format) => {
  vi.mocked(getThirdPartyProviders).mockResolvedValue({ ...catalog, providers: [{ ...provider, protocol }] });
  vi.mocked(createProvider).mockImplementation(async p => p as Provider);
  const { user } = await picker();
  await user.click(await screen.findByRole('button', { name: /Example Gateway/ }));
  expect(screen.getByRole('tab', { name: 'Custom model API' })).toHaveAttribute('aria-selected', 'true');
  expect(screen.getByLabelText('Provider name')).toHaveValue(provider.name);
  expect(screen.getByLabelText('API URL')).toHaveValue(provider.base_url);
  expect(screen.getByLabelText('Protocol')).toHaveValue(protocol);
  expect(screen.getByLabelText('API')).toHaveValue(protocol);
  const key = screen.getByLabelText('API key');
  expect(key).toHaveValue('');
  expect(key).toHaveAccessibleDescription(/EXAMPLE_KEY/);
  expect(screen.getAllByLabelText('Context window')[0]).toHaveValue('128K');
  expect(screen.getAllByLabelText('Max output tokens')[0]).toHaveValue('4096');
  expect(screen.getAllByLabelText('Image')[0]).toBeChecked();
  expect(screen.getAllByLabelText('Image')[1]).not.toBeChecked();
  expect(createProvider).not.toHaveBeenCalled();
  await user.type(key, 'fixture');
  await user.click(within(key.closest('form')!).getByRole('button', { name: 'Add provider' }));
  expect(createProvider).toHaveBeenCalledWith(expect.objectContaining({
    id: 'testgateway', category: 'custom', apiKey: 'fixture', format, protocol,
    models: [expect.objectContaining({ id: 'm', contextWindow: 128000, maxTokens: 4096, inputTypes: ['text', 'image'], api: protocol }),
      expect.objectContaining({ id: 't', inputTypes: ['text'], api: protocol })],
  }));
  expect(await screen.findByText('Saved to the local configuration file')).toBeVisible();
});
