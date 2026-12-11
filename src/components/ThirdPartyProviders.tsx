import { useEffect, useRef, useState } from 'react';
import { getThirdPartyProviders, type ThirdPartyCatalog, type ThirdPartyProvider } from '../api';
import { useI18n } from '../hooks/useI18n';

const PAGE_SIZE = 8;

function host(url: string) {
  try { return new URL(url).host; } catch { return url; }
}

function CatalogPage({ providers, search, onSelect }: {
  providers: ThirdPartyProvider[]; search: string; onSelect: (entry: ThirdPartyProvider) => void;
}) {
  const { t } = useI18n();
  const [page, setPage] = useState(0);
  const list = useRef<HTMLDivElement>(null);
  const query = search.trim().toLowerCase();
  const matches = providers.filter(p => !query || [p.name, p.id, host(p.base_url)].some(s => s.toLowerCase().includes(query)));
  const total = Math.max(1, Math.ceil(matches.length / PAGE_SIZE));
  return <div ref={list} role="region" tabIndex={0} aria-label={t('providerSettings.knownProviders')} className="rounded-lg focus-visible:outline-accent" onKeyDown={e => {
    if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
    e.preventDefault();
    list.current?.focus();
    setPage(p => Math.max(0, Math.min(total - 1, p + (e.key === 'ArrowLeft' ? -1 : 1))));
  }}>
    <ul className="divide-y divide-deepseek-border">
      {matches.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE).map(p => <li key={p.id}>
        <button type="button" onClick={() => onSelect(p)} className="w-full rounded-lg px-3 py-2 text-start hover:bg-deepseek-hover focus-visible:outline-accent">
          <span className="flex items-baseline justify-between gap-2"><strong className="truncate text-sm">{p.name}</strong><span className="shrink-0 text-xs text-deepseek-textSecondary">{t('providerSettings.modelCount', { count: p.models.length })}</span></span>
          <span className="block break-words text-xs text-deepseek-textSecondary">{p.protocol} · {host(p.base_url)}</span>
        </button>
      </li>)}
    </ul>
    {!matches.length && <p className="p-3 text-sm text-deepseek-textSecondary">{t('search.noResults')}</p>}
    <div className="flex items-center justify-between gap-2 border-t border-deepseek-border pt-2 text-xs">
      <button type="button" className="btn btn-secondary" disabled={!page} onClick={() => setPage(page - 1)}>{t('providerSettings.prevPage')}</button>
      <span aria-live="polite">{t('providerSettings.catalogPage', { page: page + 1, total })}</span>
      <button type="button" className="btn btn-secondary" disabled={page + 1 === total} onClick={() => setPage(page + 1)}>{t('providerSettings.nextPage')}</button>
    </div>
  </div>;
}

export default function ThirdPartyProviders({ search, onSelect }: { search: string; onSelect: (entry: ThirdPartyProvider) => void }) {
  const { t, locale } = useI18n();
  const [attempt, setAttempt] = useState(0);
  const [catalog, setCatalog] = useState<ThirdPartyCatalog | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let active = true;
    getThirdPartyProviders(attempt > 0).then(data => { if (active) setCatalog(data); })
      .catch(err => { if (active) setError(String(err.message || err)); });
    return () => { active = false; };
  }, [attempt]);

  if (error !== null) return <div className="space-y-2"><p role="alert" className="alert-danger">{t('providerSettings.catalogError')} {error}</p>
    <button type="button" className="btn btn-secondary" onClick={() => { setError(null); setAttempt(n => n + 1); }}>{t('common.retry')}</button></div>;
  if (!catalog) return <p role="status" className="text-sm text-deepseek-textSecondary">{t('common.loading')}</p>;
  return <>
    {catalog.stale && <p className="text-xs text-deepseek-textSecondary">{t('providerSettings.catalogCached', { date: new Date(catalog.fetched_at * 1000).toLocaleDateString(locale, { timeZone: 'UTC' }) })}</p>}
    <CatalogPage key={search} providers={catalog.providers} search={search} onSelect={onSelect} />
  </>;
}
