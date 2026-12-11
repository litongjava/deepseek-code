import { useState } from 'react';
import { X } from 'lucide-react';
import type { CreateTaskRequest, TaskInfo } from '../utils/tauriAPI';
import { getErrorMessage } from '../utils/errorHelpers';
import { useI18n } from '../hooks/useI18n';

interface NewTaskModalProps {
  onClose: () => void;
  onSave: (task: CreateTaskRequest) => Promise<void>;
  initialTask?: TaskInfo;
}

const CRON_PRESETS = [
  { label: 'tasks.everyMinute', value: '* * * * *' },
  { label: 'tasks.every5Minutes', value: '*/5 * * * *' },
  { label: 'tasks.every15Minutes', value: '*/15 * * * *' },
  { label: 'tasks.everyHour', value: '0 * * * *' },
  { label: 'tasks.midnight', value: '0 0 * * *' },
  { label: 'tasks.daily9', value: '0 9 * * *' },
  { label: 'tasks.monday9', value: '0 9 * * 1' },
  { label: 'tasks.weekday9', value: '0 9 * * 1-5' },
];

const TASK_TYPES = [
  { value: 'prompt', label: 'tasks.prompt' },
  { value: 'webhook', label: 'tasks.webhook' },
  { value: 'system', label: 'tasks.system' },
  { value: 'report', label: 'tasks.report' },
];

export default function NewTaskModal({ onClose, onSave, initialTask }: NewTaskModalProps) {
  const { t } = useI18n();
  const [name, setName] = useState(initialTask?.name ?? '');
  const [description, setDescription] = useState(initialTask?.description ?? '');
  const [cronExpression, setCronExpression] = useState(initialTask?.cron_expression ?? '');
  const [taskType, setTaskType] = useState(initialTask?.task_type ?? 'prompt');
  const [taskConfig, setTaskConfig] = useState(initialTask?.task_config ?? '');
  const [conversationId, setConversationId] = useState(initialTask?.conversation_id ?? '');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');

  const handleSave = async () => {
    if (saving || !name.trim() || !cronExpression.trim() || !taskConfig.trim()) return;
    setSaving(true);
    setError('');
    try {
      await onSave({
        name: name.trim(),
        description: description.trim() || undefined,
        cron_expression: cronExpression.trim(),
        task_type: taskType,
        task_config: taskConfig.trim(),
        conversation_id: conversationId.trim() || undefined,
      });
    } catch (e) {
      setError(t(initialTask ? 'tasks.updateFailed' : 'tasks.createFailed', { error: getErrorMessage(e, t('common.error')) }));
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-[200] flex items-center justify-center bg-black/45 px-4">
      <div role="dialog" aria-modal="true" aria-labelledby="task-editor-title" className="w-full max-w-lg rounded-2xl bg-deepseek-input border border-deepseek-border shadow-2xl">
        <div className="flex items-center justify-between px-5 py-4 border-b border-deepseek-border">
          <h3 id="task-editor-title" className="text-[16px] font-semibold text-deepseek-text">
            {initialTask ? t('tasks.editTask') : t('tasks.newScheduledTask')}
          </h3>
          <button
            onClick={onClose}
            aria-label={t('common.close')}
            disabled={saving}
            className="p-1.5 rounded-lg hover:bg-deepseek-btn-hover text-deepseek-textSecondary hover:text-deepseek-text transition-colors"
          >
            <X size={18} />
          </button>
        </div>

        <fieldset disabled={saving} className="px-5 py-4 space-y-4 max-h-[70vh] overflow-y-auto">
          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.name')}
            </label>
            <input
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder={t('tasks.namePlaceholder')}
              className="w-full px-3 py-2 text-[13px] text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors placeholder:text-deepseek-textSecondary/60"
            />
          </div>

          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.description')}
            </label>
            <input
              type="text"
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              placeholder={t('tasks.descriptionPlaceholder')}
              className="w-full px-3 py-2 text-[13px] text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors placeholder:text-deepseek-textSecondary/60"
            />
          </div>

          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.cron')}
            </label>
            <input
              type="text"
              value={cronExpression}
              onChange={(e) => setCronExpression(e.target.value)}
              placeholder={t('tasks.cronPlaceholder')}
              className="w-full px-3 py-2 text-[13px] font-mono text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors placeholder:text-deepseek-textSecondary/60"
            />
            <div className="flex flex-wrap gap-1.5 mt-2">
              {CRON_PRESETS.map((preset) => (
                <button
                  key={preset.value}
                  onClick={() => setCronExpression(preset.value)}
                  className={`px-2 py-1 text-[11px] rounded-md border transition-colors ${
                    cronExpression === preset.value
                      ? 'bg-deepseek-accent/10 border-deepseek-accent text-deepseek-accent'
                      : 'border-deepseek-border text-deepseek-textSecondary hover:bg-deepseek-btn-hover hover:text-deepseek-text'
                  }`}
                >
                  {t(preset.label)}
                </button>
              ))}
            </div>
          </div>

          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.type')}
            </label>
            <select
              value={taskType}
              onChange={(e) => setTaskType(e.target.value)}
              className="w-full px-3 py-2 text-[13px] text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors"
            >
              {TASK_TYPES.map((type) => (
                <option key={type.value} value={type.value}>
                  {t(type.label)}
                </option>
              ))}
            </select>
          </div>

          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.config')}
            </label>
            <textarea
              value={taskConfig}
              onChange={(e) => setTaskConfig(e.target.value)}
              placeholder={taskType === 'prompt' ? t('tasks.promptPlaceholder') : t('tasks.configPlaceholder')}
              rows={4}
              className="w-full px-3 py-2 text-[13px] text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors placeholder:text-deepseek-textSecondary/60 resize-none"
            />
          </div>

          <div>
            <label className="block text-[12px] font-medium text-deepseek-textSecondary mb-1.5">
              {t('tasks.conversation')}
            </label>
            <input
              type="text"
              value={conversationId}
              onChange={(e) => setConversationId(e.target.value)}
              placeholder={t('tasks.conversationPlaceholder')}
              className="w-full px-3 py-2 text-[13px] text-deepseek-text bg-deepseek-bg border border-deepseek-border rounded-lg outline-none focus:border-deepseek-accent transition-colors placeholder:text-deepseek-textSecondary/60"
            />
          </div>
        </fieldset>

        {error && <p role="alert" className="px-5 pb-3 text-[13px] text-red-600 dark:text-red-400">{error}</p>}
        <div className="flex items-center justify-end gap-2 px-5 py-4 border-t border-deepseek-border">
          <button
            onClick={onClose}
            disabled={saving}
            className="px-4 py-2 text-[13px] font-medium text-deepseek-textSecondary hover:text-deepseek-text transition-colors rounded-lg hover:bg-deepseek-btn-hover"
          >
            {t('common.cancel')}
          </button>
          <button
            onClick={handleSave}
            disabled={saving || !name.trim() || !cronExpression.trim() || !taskConfig.trim()}
            className="px-5 py-2 text-[13px] font-medium text-white bg-deepseek-accent rounded-lg hover:opacity-90 disabled:opacity-50 disabled:cursor-not-allowed transition-all"
          >
            {initialTask ? t('tasks.saveChanges') : t('tasks.create')}
          </button>
        </div>
      </div>
    </div>
  );
}