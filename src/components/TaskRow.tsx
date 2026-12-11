import React from 'react';
import { Clock, Edit, History, Trash2, Play, ToggleLeft, ToggleRight } from 'lucide-react';
import { TaskInfo } from '../utils/tauriAPI';
import { useI18n } from '../hooks/useI18n';

interface TaskRowProps {
  task: TaskInfo;
  onToggle: (id: string, enabled: boolean) => void;
  onEdit: () => void;
  onDelete: () => void;
  onExecute: () => void;
  onHistory: () => void;
}

function formatLastRun(lastRunAt: string, lastRunStatus: string | null, language: string): string {
  const date = new Date(lastRunAt);
  const time = date.toLocaleTimeString(language, { hour: '2-digit', minute: '2-digit' });
  const mon = date.toLocaleDateString(language, { month: 'short', day: 'numeric' });
  const status = lastRunStatus === 'success' ? '✓' : lastRunStatus === 'failed' ? '✗' : '';
  return `${status} ${mon} ${time}`;
}

function configPreview(task: TaskInfo): string {
  const key = task.task_type === 'webhook' ? 'url' : task.task_type === 'system' ? 'command' : 'prompt';
  try {
    const value = JSON.parse(task.task_config)?.[key];
    if (typeof value === 'string') return value;
  } catch { /* Commands and prompts can also be plain text. */ }
  return task.task_config;
}

export default function TaskRow({ task, onToggle, onEdit, onDelete, onExecute, onHistory }: TaskRowProps) {
  const { t, locale } = useI18n();
  const preview = configPreview(task);
  const nextRun = task.is_enabled && task.next_run_at
    ? new Date(task.next_run_at).toLocaleString(locale, { dateStyle: 'short', timeStyle: 'short' }) : '—';
  const statusColor = task.is_enabled
    ? 'text-green-600 dark:text-green-400'
    : 'text-deepseek-textSecondary';

  return (
    <div className="flex flex-wrap items-center gap-3 px-4 py-3 border-b border-deepseek-border hover:bg-deepseek-hover/50 transition-colors group">
      <div className="flex items-center gap-2 grow basis-48 min-w-0">
        <div className={`w-2 h-2 rounded-full shrink-0 ${task.is_enabled ? 'bg-green-500' : 'bg-gray-400'}`} />
        <div className="flex flex-col min-w-0">
          <span className="text-[13px] font-medium text-deepseek-text truncate">{task.name}</span>
          <span className="text-[11px] text-deepseek-textSecondary truncate font-mono">{task.cron_expression}</span>
          <span className="text-[12px] text-deepseek-text truncate" title={preview}>{preview}</span>
          <span className="text-[11px] text-deepseek-textSecondary">{t('tasks.nextRun', { time: nextRun })}</span>
        </div>
      </div>

      <div className="flex items-center gap-1 text-[11px] text-deepseek-textSecondary shrink-0">
        <Clock size={12} />
        <span>{task.last_run_at ? formatLastRun(task.last_run_at, task.last_run_status, locale) : t('tasks.notRun')}</span>
      </div>

      <div className="flex items-center gap-0.5 shrink-0">
        <span className={`text-[11px] px-1.5 py-0.5 rounded ${statusColor} bg-deepseek-hover`}>
          {task.is_enabled ? t('tasks.enabled') : t('tasks.disabled')}
        </span>
      </div>

      <div className="flex items-center gap-0.5 shrink-0">
        <button
          onClick={() => onToggle(task.id, !task.is_enabled)}
          className="p-1.5 rounded-md hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-deepseek-text transition-colors"
          title={task.is_enabled ? t('tasks.disable') : t('tasks.enable')}
        >
          {task.is_enabled ? <ToggleRight size={16} /> : <ToggleLeft size={16} />}
        </button>
        <button
          onClick={onExecute}
          className="p-1.5 rounded-md hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-green-600 transition-colors"
          title={t('tasks.execute')}
        >
          <Play size={14} />
        </button>
        <button
          onClick={onHistory}
          className="p-1.5 rounded-md hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-deepseek-text transition-colors"
          title={t('tasks.history')}
        >
          <History size={14} />
        </button>
        <button
          onClick={onEdit}
          className="p-1.5 rounded-md hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-deepseek-text transition-colors"
          title={t('sidebar.edit')}
        >
          <Edit size={14} />
        </button>
        <button
          onClick={onDelete}
          className="p-1.5 rounded-md hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-red-500 transition-colors"
          title={t('common.delete')}
        >
          <Trash2 size={14} />
        </button>
      </div>
    </div>
  );
}
