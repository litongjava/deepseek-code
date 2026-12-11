import { useState } from 'react';
import { useI18n } from '../hooks/useI18n';
import type { TaskInfo, TaskRunInfo } from '../utils/tauriAPI';
import Modal from './ui/Modal';

export interface HistoryState {
  task: TaskInfo;
  runs?: TaskRunInfo[];
  error?: string;
}

function RunOutput({ text }: { text: string }) {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  const preview = text.slice(0, 400).split('\n', 6).join('\n');
  const truncated = preview.length < text.length;
  return <>
    <pre className="mt-2 whitespace-pre-wrap break-words rounded bg-deepseek-bg p-2">{truncated && !expanded ? `${preview}…` : text}</pre>
    {truncated && <button aria-expanded={expanded} onClick={() => setExpanded(!expanded)} className="text-deepseek-accent hover:underline">
      {t(expanded ? 'sidebar.showLess' : 'sidebar.showMore')}
    </button>}
  </>;
}

export default function TaskRunHistory({ history, onClose }: { history: HistoryState; onClose: () => void }) {
  const { t, locale } = useI18n();
  const { task, runs, error } = history;
  const duration = new Intl.NumberFormat(locale, { style: 'unit', unit: 'millisecond' });
  return <Modal isOpen onClose={onClose} title={t('tasks.history')} description={task.name}>
    {error != null ? <p role="alert" className="text-red-600">{error}</p> : !runs ? <p role="status">{t('common.loading')}</p>
      : !runs.length ? <p>{t('tasks.notRun')}</p> : <ol className="space-y-3 text-[13px]">
        {runs.map(run => <li key={run.id} className="border-t border-deepseek-border pt-2">
          <div className="flex flex-wrap items-center gap-3">
            <time dateTime={run.started_at}>{new Date(run.started_at).toLocaleString(locale)}</time>
            <strong>{run.status === 'success' ? t('toolPanel.statusDone') : run.status === 'failed' ? t('toolPanel.statusError') : run.status === 'running' ? t('toolPanel.statusRunning') : run.status}</strong>
            <span className="text-deepseek-textSecondary">{run.duration_ms == null ? '—' : duration.format(run.duration_ms)}</span>
          </div>
          <RunOutput text={[run.output, run.error_message].filter(Boolean).join('\n') || t('toolPanel.noOutput')} />
        </li>)}
      </ol>}
  </Modal>;
}
