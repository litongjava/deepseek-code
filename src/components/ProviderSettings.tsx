import React, { useEffect, useState } from 'react';
import { Plus, Trash2, Eye, EyeOff, RefreshCw } from 'lucide-react';
import { getProviders, createProvider, updateProvider, deleteProvider, fetchProviderModels, Provider, ProviderModel } from '../api';
import catalog from '../data/providerCatalog.json';
import { formatTokenLimit, parseTokenLimit } from '../utils/modelConfig';
import { inferModelCapabilities, mergeDiscoveredModel } from '../utils/modelCapabilities';
import ModeModelDefaults from './ModeModelDefaults';
import ThirdPartyProviders from './ThirdPartyProviders';
import type { ThirdPartyProvider } from '../api';
import { useI18n } from '../hooks/useI18n';

const inputClass = 'field-control';
const buttonClass = 'btn btn-secondary';
const API_OPTIONS = [
  { value: 'openai-responses', label: 'OpenAI Responses (openai-responses)' },
  { value: 'openai-completions', label: 'OpenAI Chat Completions (openai-completions)' },
  { value: 'anthropic-messages', label: 'Anthropic Messages (anthropic-messages)' },
  { value: 'google-generative-ai', label: 'Google Gemini (google-generative-ai)' },
] as const;

const PROTOCOLS_BY_API: Record<string, { value: string; label: string }[]> = {
  'openai-responses': [
    { value: 'openai-responses', label: 'OpenAI Responses (openai-responses)' },
    { value: 'openai-codex-responses', label: 'Codex Responses — cache reuse (openai-codex-responses)' },
    { value: 'azure-openai-responses', label: 'Azure OpenAI Responses (azure-openai-responses)' },
  ],
  'openai-completions': [
    { value: 'openai-completions', label: 'OpenAI Chat Completions (openai-completions)' },
    { value: 'mistral-conversations', label: 'Mistral Conversations (mistral-conversations)' },
  ],
  'anthropic-messages': [
    { value: 'anthropic-messages', label: 'Anthropic Messages (anthropic-messages)' },
  ],
  'google-generative-ai': [
    { value: 'google-generative-ai', label: 'Google Gemini (google-generative-ai)' },
    { value: 'google-vertex', label: 'Google Vertex AI (google-vertex)' },
  ],
};

function inferApiFromProtocol(protocol?: string, format?: Provider['format']): string {
  if (protocol === 'openai-responses' || protocol === 'openai-codex-responses' || protocol === 'azure-openai-responses') return 'openai-responses';
  if (protocol === 'openai-completions' || protocol === 'mistral-conversations') return 'openai-completions';
  if (protocol === 'anthropic-messages') return 'anthropic-messages';
  if (protocol === 'google-generative-ai' || protocol === 'google-vertex') return 'google-generative-ai';
  if (format === 'anthropic') return 'anthropic-messages';
  if (format === 'gemini') return 'google-generative-ai';
  return 'openai-completions';
}

function formatForApi(api: string): Provider['format'] {
  if (api === 'anthropic-messages') return 'anthropic';
  if (api === 'google-generative-ai') return 'gemini';
  return 'openai';
}

function hydrateCustomTransport(p: Provider): Provider {
  if (p.category === 'builtin') return p;
  const protocol = p.protocol || p.models.find(m => m.api)?.api;
  const api = p.api || inferApiFromProtocol(protocol, p.format);
  const options = PROTOCOLS_BY_API[api] || PROTOCOLS_BY_API['openai-responses'];
  const resolvedProtocol = protocol && options.some(o => o.value === protocol) ? protocol : options[0].value;
  return { ...p, api, protocol: resolvedProtocol };
}

const emptyProvider = (): Provider => ({ id: '', name: '', baseUrl: '', apiKey: '', format: 'openai', api: 'openai-responses', protocol: 'openai-responses', category: 'custom', enabled: true, models: [], webSearchStrategy: 'auto' });

function TokenField({ label, placeholder, value, onChange }: { label: string; placeholder: string; value?: number; onChange: (value?: number) => void }) {
  const [text, setText] = useState(formatTokenLimit(value));
  const [error, setError] = useState('');
  useEffect(() => setText(formatTokenLimit(value)), [value]);
  return <label className="block text-[12px] font-medium text-deepseek-textSecondary">{label}
    <input aria-label={label} className={`${inputClass} mt-1`} value={text} placeholder={placeholder}
      onChange={e => { setText(e.target.value); try { parseTokenLimit(e.target.value); setError(''); e.target.setCustomValidity(''); } catch (err) { const message = (err as Error).message; setError(message); e.target.setCustomValidity(message); } }}
      onBlur={() => { try { onChange(parseTokenLimit(text)); } catch {} }} />
    {error && <span className="text-danger">{error}</span>}
  </label>;
}

export default function ProviderSettings() {
  const { t } = useI18n();
  const protocolLabel = (opt: { value: string; label: string }) => opt.value === 'openai-codex-responses' ? t('providerSettings.codexCache') : opt.label;
  const [providers, setProviders] = useState<Provider[]>([]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [draft, setDraft] = useState<Provider | null>(null);
  const [adding, setAdding] = useState(false);
  const [category, setCategory] = useState<'builtin' | 'custom'>('builtin');
  const [builtinId, setBuiltinId] = useState('deepseek');
  const [catalogOpen, setCatalogOpen] = useState(false);
  const [catalogKeyHint, setCatalogKeyHint] = useState<string | null>(null);
  const browsing = adding && category === 'builtin' && catalogOpen;
  const [showKey, setShowKey] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [page, setPage] = useState(0);
  const [search, setSearch] = useState('');
  const pageSize = 10;
  const select = (p: Provider) => { setSelectedId(p.id); setDraft(hydrateCustomTransport(structuredClone(p))); setAdding(false); setError(''); setNotice(''); setPage(0); setSearch(''); setShowKey(false); };
  useEffect(() => { getProviders().then(list => { setProviders(list); if (list[0]) select(list[0]); }).catch(e => setError(e.message)); }, []);
  const edit = (patch: Partial<Provider>) => { setDraft(p => p ? { ...p, ...patch } : p); setNotice(''); };
  const chooseBuiltin = (id: string) => {
    const entry = catalog.providers.find(p => p.id === id)!;
    setCatalogOpen(false); setSearch('');
    setBuiltinId(id);
    setDraft({ ...emptyProvider(), id: entry.id, name: entry.name, baseUrl: entry.baseUrl, category: 'builtin', builtinId: id, format: 'harness', models: entry.models.map(m => ({ ...m, inputTypes: m.inputTypes ?? ['text', 'image'], maxTokens: Math.min(m.maxTokens, m.contextWindow) })) as ProviderModel[] });
    setPage(0);
  };
  const resetCatalog = () => { setCatalogOpen(false); setCatalogKeyHint(null); };
  const beginAdd = () => { resetCatalog(); setAdding(true); setSelectedId(null); setCategory('builtin'); chooseBuiltin(builtinId); setError(''); setNotice(''); setSearch(''); setShowKey(false); };
  const chooseThirdParty = (p: ThirdPartyProvider) => {
    setDraft({ ...emptyProvider(), id: p.id.replace(/[^A-Za-z0-9_\s-]/g, '').toLowerCase().replace(/[\s-]+/g, '-').replace(/^-|-$/g, '') || 'custom-provider',
      name: p.name, baseUrl: p.base_url, format: formatForApi(p.protocol), api: p.protocol, protocol: p.protocol,
      models: p.models.map(m => ({ id: m.id, name: m.name, enabled: true, api: p.protocol,
        contextWindow: m.context ?? undefined, maxTokens: m.max_output ?? undefined, inputTypes: m.input_image ? ['text', 'image'] : ['text'] })),
    });
    setCatalogKeyHint(p.key_env); setCatalogOpen(false); setCategory('custom'); setShowKey(false);
    setPage(0); setSearch(''); setError(''); setNotice('');
  };
  const save = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!draft || browsing) return;
    setError(''); setBusy(true);
    try {
      const ids = draft.models.map(m => m.id.trim());
      if (ids.some(id => !id) || new Set(ids).size !== ids.length) throw new Error(t('providerSettings.modelIdInvalid'));
      if (draft.models.some(m => !(m.inputTypes || ['text', 'image']).length)) throw new Error(t('providerSettings.inputTypeRequired'));
      const data = { ...draft, id: draft.id.trim(), name: draft.name.trim(), baseUrl: draft.baseUrl.trim(), models: draft.models.map(m => ({ ...m, id: m.id.trim(), name: m.name.trim() || m.id.trim() })) };
      const saved = adding ? await createProvider(data) : await updateProvider(selectedId!, data);
      setProviders(prev => adding ? [...prev, saved] : prev.map(p => p.id === selectedId ? saved : p));
      setSelectedId(saved.id); setDraft(hydrateCustomTransport(saved)); setAdding(false); setNotice(t('providerSettings.saved'));
    } catch (e) { setError((e as Error).message); } finally { setBusy(false); }
  };
  const remove = async () => {
    if (!selectedId || !window.confirm(t('providerSettings.confirmDelete'))) return;
    setBusy(true); setError('');
    try { await deleteProvider(selectedId); const next = providers.filter(p => p.id !== selectedId); setProviders(next); setDraft(null); setSelectedId(null); if (next[0]) select(next[0]); }
    catch (e) { setError((e as Error).message); } finally { setBusy(false); }
  };
  const fetchModels = async () => {
    if (!draft) return;
    setBusy(true); setError('');
    try {
      const models = draft.category === 'builtin'
        ? (catalog.providers.find(p => p.id === draft.builtinId)?.models || []) as ProviderModel[]
        : await fetchProviderModels(selectedId!);
      edit({ models: models.map(m => mergeDiscoveredModel(m, draft.models.find(old => old.id === m.id))) }); setPage(0);
      setNotice(t('providerSettings.modelsLoaded'));
    } catch (e) { setError((e as Error).message); } finally { setBusy(false); }
  };
  const updateModel = (index: number, patch: Partial<ProviderModel>) => { if (draft) edit({ models: draft.models.map((m, i) => {
    if (i !== index) return m;
    const updated = { ...m, ...patch };
    return patch.id !== undefined || patch.name !== undefined ? { ...updated, ...inferModelCapabilities(updated) } : updated;
  }) }); };
  const visibleModels = draft?.models.map((m, index) => ({ m, index })).filter(({ m }) => `${m.id} ${m.name}`.toLowerCase().includes(search.toLowerCase())) || [];
  const searchLabel = browsing ? t('providerSettings.searchProviders') : t('providerSettings.searchModels');
  const searchBox = <input aria-label={searchLabel} className={inputClass} value={search} placeholder={searchLabel} onChange={e => { setSearch(e.target.value); setPage(0); }} />;

  return <div>
    <ModeModelDefaults providers={providers} />
    {error && <div role="alert" className="alert-danger mb-4">{error}</div>}
    <div className="flex flex-col gap-6 min-h-[400px] animate-fade-in min-[1360px]:flex-row">
      {/* Below 1360px the settings column is too narrow for both, so the list stacks above the editor. */}
      <div className="w-full shrink-0 flex flex-col gap-2 min-[1360px]:w-[220px]">
        <div className="mb-1 flex items-center justify-between px-1"><span className="section-label">{t('providerSettings.providers')}</span><button title={t('providerSettings.addProvider')} aria-label={t('providerSettings.addProvider')} onClick={beginAdd} className="rounded-md p-1 text-deepseek-textSecondary hover:bg-deepseek-hover hover:text-deepseek-text"><Plus size={15} /></button></div>
        {providers.map(p => <button key={p.id} onClick={() => select(p)} className={`w-full flex items-center gap-2.5 px-2.5 py-2 rounded-lg border text-left transition-colors ${selectedId === p.id ? 'bg-deepseek-input border-deepseek-border shadow-xs' : 'border-transparent hover:bg-deepseek-hover'}`}>
          <span className="grid h-7 w-7 shrink-0 place-items-center rounded-md bg-accent-subtle text-[12px] font-semibold text-accent-text">{p.name.charAt(0).toUpperCase()}</span>
          <span className="min-w-0"><span className="block text-[13px] truncate">{p.name}</span><span className="text-[11px] text-deepseek-textSecondary">{t('providerSettings.modelCount', { count: p.models.length })}{!p.enabled && ` · ${t('providerSettings.disabled')}`}</span></span>
        </button>)}
      </div>
      <div className="flex-1 min-w-0">
        {draft && <form onSubmit={save} className="surface-card space-y-5 p-5">
          {adding ? <>
            <div className="segmented" role="tablist">
              {(['builtin', 'custom'] as const).map(c => <button type="button" role="tab" aria-selected={category === c} key={c} onClick={() => { resetCatalog(); setSearch(''); setCategory(c); c === 'builtin' ? chooseBuiltin(builtinId) : setDraft(emptyProvider()); setPage(0); }} className="segmented-item flex-1">{c === 'builtin' ? t('providerSettings.builtinTab') : t('providerSettings.customTab')}</button>)}
            </div>
            {category === 'builtin' && <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.provider')}<select aria-label={t('providerSettings.provider')} className={`${inputClass} mt-1`} value={builtinId} onChange={e => chooseBuiltin(e.target.value)}>{catalog.providers.map(p => <option key={p.id} value={p.id}>{p.name} ({p.id})</option>)}</select></label>}
            {category === 'builtin' && <div className="space-y-3 rounded-lg border border-deepseek-border p-3">
              <button type="button" aria-expanded={browsing} className="flex w-full items-center justify-between gap-2 text-start text-sm font-semibold text-accent-text" onClick={() => { setCatalogOpen(!browsing); setSearch(''); setPage(0); }}>
                {t('providerSettings.knownProviders')} <span className="text-xs font-normal text-deepseek-textSecondary">models.dev {browsing ? '▴' : '▾'}</span>
              </button>
              {browsing && <>{searchBox}<ThirdPartyProviders search={search} onSelect={chooseThirdParty} /></>}
            </div>}
          </> : <div className="flex items-start gap-3"><label className="flex-1 min-w-0 text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.name')}<input required aria-label={t('providerSettings.name')} className={`${inputClass} mt-1 font-medium`} value={draft.name} onChange={e => edit({ name: e.target.value })} /></label><label className="mt-5 flex items-center gap-2 text-[13px] text-deepseek-text"><input type="checkbox" className="accent-[var(--bg-deepseek-accent)]" checked={draft.enabled} onChange={e => edit({ enabled: e.target.checked })} />{t('providerSettings.enabled')}</label><button type="button" title={t('providerSettings.deleteProvider')} aria-label={t('providerSettings.deleteProvider')} onClick={remove} disabled={busy} className="btn-icon btn-icon-danger mt-5 p-2"><Trash2 size={16} /></button></div>}
          {!browsing && <><div className={`grid ${adding ? 'grid-cols-2' : 'grid-cols-1'} gap-3`}>
            <label className="text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.id')}<input required readOnly={!adding} pattern="[A-Za-z0-9._-]+" aria-label={t('providerSettings.id')} className={`${inputClass} mt-1`} value={draft.id} onChange={e => edit({ id: e.target.value })} /></label>
            {adding && <label className="text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.name')}<input required aria-label={t('providerSettings.name')} className={`${inputClass} mt-1`} value={draft.name} onChange={e => edit({ name: e.target.value })} /></label>}
          </div>
          <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.baseUrl')}<input required={draft.category !== 'builtin'} type="url" aria-label={t('providerSettings.baseUrl')} className={`${inputClass} mt-1 font-mono`} value={draft.baseUrl} onChange={e => edit({ baseUrl: e.target.value })} placeholder="https://api.example.com/v1" /></label>
          <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.apiKey')}<span className="flex items-center gap-2 mt-1"><input aria-label={t('providerSettings.apiKey')} aria-describedby={adding && catalogKeyHint ? 'catalog-key-hint' : undefined} autoFocus={adding && category === 'custom' && !!catalogKeyHint} type={showKey ? 'text' : 'password'} className={inputClass} value={draft.apiKey || ''} onChange={e => edit({ apiKey: e.target.value })} placeholder={draft.category === 'builtin' ? t('providerSettings.apiKeyBuiltinPlaceholder') : t('providerSettings.apiKeyCustomPlaceholder')} autoComplete="off" /><button type="button" aria-label={t('providerSettings.toggleKey')} onClick={() => setShowKey(!showKey)} className="btn-icon p-2">{showKey ? <EyeOff size={16} /> : <Eye size={16} />}</button></span></label>
          {adding && catalogKeyHint && <p id="catalog-key-hint" className="text-xs text-deepseek-textSecondary">{t('providerSettings.catalogKeyHint', { env: catalogKeyHint })}</p>}
          {draft.category === 'builtin' ? (
            <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.protocol')}<div className="mt-2 font-normal text-deepseek-text">{[...new Set(draft.models.map(m => m.api))].filter(Boolean).join(', ') || t('providerSettings.nativeProtocol')}</div></label>
          ) : (
            <div className="grid grid-cols-2 gap-3">
              <label className="block text-[12px] font-medium text-deepseek-textSecondary">API
                <select aria-label="API" className={`${inputClass} mt-1`} value={draft.api || 'openai-responses'} onChange={e => {
                  const nextApi = e.target.value;
                  const nextProtocol = (PROTOCOLS_BY_API[nextApi] || PROTOCOLS_BY_API['openai-responses'])[0].value;
                  edit({ api: nextApi, protocol: nextProtocol, format: formatForApi(nextApi), models: draft.models.map(m => ({ ...m, api: nextProtocol })) });
                }}>
                  {API_OPTIONS.map(opt => <option key={opt.value} value={opt.value}>{opt.label}</option>)}
                </select>
              </label>
              <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.protocol')}
                <select aria-label="Protocol" className={`${inputClass} mt-1`} value={draft.protocol || 'openai-responses'} onChange={e => {
                  const nextProtocol = e.target.value;
                  edit({ protocol: nextProtocol, models: draft.models.map(m => ({ ...m, api: nextProtocol })) });
                }}>
                  {(PROTOCOLS_BY_API[draft.api || 'openai-responses'] || PROTOCOLS_BY_API['openai-responses']).map(opt => <option key={opt.value} value={opt.value}>{protocolLabel(opt)}</option>)}
                </select>
              </label>
            </div>
          )}
          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.webSearch')}<select aria-label={t('providerSettings.webSearch')} aria-describedby="web-search-help" className={`${inputClass} mt-1`} value={draft.webSearchStrategy || 'auto'} onChange={e => edit({ webSearchStrategy: e.target.value as Provider['webSearchStrategy'] })}>
              <option value="auto">{t('providerSettings.searchAuto')}</option>
              <option value="openai_native">{t('providerSettings.searchOpenai')}</option>
              <option value="anthropic_native">{t('providerSettings.searchAnthropic')}</option>
              <option value="deepseek_native">{t('providerSettings.searchDeepseek')}</option>
              <option value="public">{t('providerSettings.searchPublic')}</option>
              <option value="disabled">{t('providerSettings.searchDisabled')}</option>
              {(draft.webSearchStrategy === 'dashscope' || draft.webSearchStrategy === 'bigmodel') && <option value={draft.webSearchStrategy}>{t('providerSettings.searchLegacy', { value: draft.webSearchStrategy })}</option>}
            </select></label>
            <p id="web-search-help" className="mt-2 text-[12px] leading-[18px] text-deepseek-textSecondary">{t('providerSettings.searchHelp')}</p>
          </div>
          <div className="border-t border-deepseek-border pt-4 space-y-3">
            <div className="flex items-center gap-2"><h4 className="flex-1 text-[14px] font-semibold">{t('providerSettings.models')}</h4><button type="button" disabled={busy || (adding && draft.category !== 'builtin')} onClick={fetchModels} className={buttonClass}><RefreshCw size={12} className="inline mr-1" />{t('providerSettings.fetchModels')}</button><button type="button" onClick={() => { edit({ models: [...draft.models, { id: `model-${Date.now()}`, name: t('providerSettings.newModel'), enabled: true, inputTypes: ['text', 'image'], api: draft.category === 'builtin' ? draft.models[0]?.api : (draft.protocol || 'openai-responses') }] }); setSearch(''); setPage(Math.floor(draft.models.length / pageSize)); }} className={buttonClass}>{t('providerSettings.addModel')}</button></div>
            {searchBox}
            <p className="text-[12px] leading-[18px] text-deepseek-textSecondary">{t('providerSettings.modelsHelp')}</p>
            {visibleModels.slice(page * pageSize, (page + 1) * pageSize).map(({ m, index }) => <div key={index} className="border border-deepseek-border rounded-lg p-3 space-y-3">
              <div className="flex gap-2 items-center"><input type="checkbox" aria-label={t('providerSettings.enableModel', { name: m.name })} checked={m.enabled !== false} onChange={e => updateModel(index, { enabled: e.target.checked })} /><input required aria-label={t('providerSettings.modelId')} className={inputClass} value={m.id} onChange={e => updateModel(index, { id: e.target.value })} /><input required aria-label={t('providerSettings.modelName')} className={inputClass} value={m.name} onChange={e => updateModel(index, { name: e.target.value })} /><button type="button" className="btn-icon btn-icon-danger p-2" aria-label={t('providerSettings.deleteModel', { name: m.name })} onClick={() => { edit({ models: draft.models.filter((_, i) => i !== index) }); setPage(0); }}><Trash2 size={14} /></button></div>
              <div className="grid grid-cols-2 gap-2"><TokenField label={t('providerSettings.contextWindow')} placeholder="256K / 1M" value={m.contextWindow} onChange={value => updateModel(index, { contextWindow: value })} /><TokenField label={t('providerSettings.maxOutput')} placeholder="32K" value={m.maxTokens} onChange={value => updateModel(index, { maxTokens: value })} /></div>
              <div className="text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.inputTypes')}<div className="flex gap-4 mt-1 text-deepseek-text">{['text', 'image'].map(type => <label key={type} className="flex gap-1.5 items-center"><input type="checkbox" checked={(m.inputTypes || ['text', 'image']).includes(type)} onChange={e => { const input = m.inputTypes || ['text', 'image']; updateModel(index, { inputTypes: e.target.checked ? [...input, type] : input.filter(t => t !== type) }); }} />{type === 'text' ? t('providerSettings.text') : t('providerSettings.image')}</label>)}</div></div>
              <label className="block text-[12px] font-medium text-deepseek-textSecondary">{t('providerSettings.imageMode')}<select aria-label={`${t('providerSettings.imageMode')} ${m.name}`} className={`${inputClass} mt-1`} value={m.imageMode || 'auto'} onChange={e => updateModel(index, { imageMode: e.target.value === 'auto' ? null : e.target.value as ProviderModel['imageMode'] })}>
                <option value="auto">{t('providerSettings.imageAuto')}</option>
                <option value="preserve">{t('providerSettings.imagePreserve')}</option>
                <option value="ocr_text">{t('providerSettings.imageOcr')}</option>
              </select></label>
            </div>)}
            {!visibleModels.length && <p className="text-[13px] text-deepseek-textSecondary">{t('providerSettings.noModels')}</p>}
            {visibleModels.length > pageSize && <div className="flex justify-between items-center text-xs"><button type="button" disabled={!page} onClick={() => setPage(page - 1)} className={buttonClass}>{t('providerSettings.prevPage')}</button>{page + 1} / {Math.ceil(visibleModels.length / pageSize)}<button type="button" disabled={(page + 1) * pageSize >= visibleModels.length} onClick={() => setPage(page + 1)} className={buttonClass}>{t('providerSettings.nextPage')}</button></div>}
          </div>
          <div className="flex justify-end items-center gap-2 border-t border-deepseek-border pt-4"><span role="status" className="text-xs text-deepseek-textSecondary flex-1">{notice}</span><button type="button" disabled={busy} className={buttonClass} onClick={() => { const original = providers.find(p => p.id === selectedId) || providers[0]; if (original) select(original); else { setDraft(null); setAdding(false); } }}>{t('providerSettings.cancel')}</button><button type="submit" disabled={busy} className="btn btn-primary">{busy ? t('providerSettings.saving') : adding ? t('providerSettings.apply') : t('providerSettings.save')}</button></div>
          </>}
        </form>}
      </div>
    </div>
  </div>;
}
