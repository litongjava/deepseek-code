import { useState } from 'react';
import { invokeDesktop as invoke } from '../platform/native';
import { useI18n } from '../hooks/useI18n';

interface Report {
  definition: { id: string; tools: string[]; legacy: { name: string; when_to_use: string; model: string; base_dir: string } };
  preview: boolean; skipped: boolean; imported: boolean; backup: string | null;
}
export default function AgentLegacyImport({ onImported }: { onImported: () => Promise<void> }) {
  const { t, locale } = useI18n();
  const [source, setSource] = useState('');
  const [id, setId] = useState('');
  const [report, setReport] = useState<Report | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const run = async (preview: boolean) => {
    setBusy(true); setReport(null); setError('');
    try {
      const result = await invoke<Report>('peripheral_command', { request: { action: 'agent_import_legacy', source, id, preview } });
      setReport(result);
      if (!preview) await onImported();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  return <details className="space-y-2"><summary>{t('legacyAgent.title')}</summary>
    <p className="text-xs">{t('legacyAgent.instructions')}</p>
    <input aria-label={t('legacyAgent.path')} className="w-full rounded border p-2" disabled={busy} value={source} onChange={e => { setSource(e.target.value); setReport(null); }} placeholder={t('legacyAgent.pathHint')} />
    <input aria-label={t('legacyAgent.id')} className="w-full rounded border p-2" disabled={busy} value={id} onChange={e => { setId(e.target.value); setReport(null); }} placeholder={t('legacyAgent.idHint', { example: 'legacy-review' })} />
    <button disabled={busy || !id.trim() || !source.trim()} className="rounded border p-2" onClick={() => void run(true)}>{t('legacyAgent.preview')}</button>
    <button disabled={busy || !report?.preview || report.skipped} className="rounded border p-2" onClick={() => void run(false)}>{t('legacyAgent.confirm')}</button>
    {report && <div role="status">
      <p>{t(report.preview ? 'legacyAgent.previewStatus' : 'legacyAgent.doneStatus', { id: report.definition.id })}</p>
      {report.skipped && <p>{t('legacyAgent.skipped')}</p>}
      <p>{t('legacyAgent.tools', { tools: new Intl.ListFormat(locale).format(report.definition.tools) || t('legacyAgent.none') })}</p>
      <p>{t('legacyAgent.origin', { name: report.definition.legacy.name, purpose: report.definition.legacy.when_to_use })}</p>
      <p>{t('legacyAgent.runtime', { model: report.definition.legacy.model, directory: report.definition.legacy.base_dir })}</p>
      {report.backup && <p>{t('legacyAgent.backup', { path: report.backup })}</p>}
    </div>}
    {error && <p role="alert">{error}</p>}
  </details>;
}
