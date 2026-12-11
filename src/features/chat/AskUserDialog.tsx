import { CircleHelp } from 'lucide-react';
import { answerUserQuestion } from '../../api';
import { useI18n } from '../../hooks/useI18n';
import { useToolStore } from '../../stores/useToolStore';

export default function AskUserDialog({ sessionId }: { sessionId?: string | null }) {
  const dialog = useToolStore(state => state.askUserDialog);
  const setDialog = useToolStore(state => state.setAskUserDialog);
  const { t } = useI18n();
  if (!dialog || dialog.planApprovalRequest) return null;

  function setAnswer(question: string, value: string) {
    setDialog(prev => prev && { ...prev, answers: { ...prev.answers, [question]: value } });
  }

  return (
    <div className="fixed inset-0 z-[200] flex items-center justify-center bg-black/40">
      <form key={dialog.request_id} role="dialog" aria-modal="true" aria-labelledby="ask-user-title"
        className="bg-deepseek-bg border border-deepseek-border rounded-2xl shadow-xl w-[480px] max-h-[80vh] overflow-y-auto"
        onClick={e => e.stopPropagation()}
        onSubmit={async e => {
          e.preventDefault();
          const target = dialog.session_id || sessionId;
          if (!target) return;
          const fields = new FormData(e.currentTarget);
          const answers = { ...dialog.answers };
          dialog.questions.forEach((q, i) => {
            if (!q.multiSelect) return;
            // Successful checkbox controls appear in option order, not click order.
            const picks = fields.getAll(`pick-${i}`).map(String);
            const other = String(fields.get(`other-${i}`) ?? '').trim();
            if (other) picks.push(other);
            answers[q.question] = picks.length ? picks.join(', ') : 'The user submitted no choices.';
          });
          setDialog(null);
          try {
            await answerUserQuestion(target, dialog.request_id, dialog.tool_use_id, answers);
          } catch (err) {
            console.error('Failed to send answer:', err);
          }
        }}>
        <div className="px-5 pt-5 pb-3">
          <h3 id="ask-user-title" className="text-[15px] font-semibold text-deepseek-text mb-1 flex items-center gap-2">
            <CircleHelp size={18} /> DeepSeek Code needs your input
          </h3>
        </div>
        <div className="px-5 pb-4 flex flex-col gap-4">
          {dialog.questions.map((q, i) => (
            <fieldset key={q.question} className="flex flex-col gap-1.5">
              <legend className="mb-1.5 text-[13px] font-medium text-deepseek-text">{q.question}</legend>
              {q.multiSelect && <p className="text-[12px] text-deepseek-textSecondary">{t('chat.selectAllThatApply')}</p>}
              {q.options?.map((opt, j) => {
                const contents = <span className="flex flex-col">
                  <span className="font-medium text-deepseek-text">{opt.label}</span>
                  {opt.description && <span className="text-[12px] text-deepseek-textSecondary mt-0.5">{opt.description}</span>}
                </span>;
                const base = 'text-left px-3 py-2 rounded-lg border text-[13px] transition-colors';
                return q.multiSelect ? (
                  <label key={j} className={`${base} flex items-center gap-2 cursor-pointer border-deepseek-border hover:bg-deepseek-hover has-[:checked]:border-accent has-[:checked]:bg-accent-subtle`}>
                    <input type="checkbox" name={`pick-${i}`} value={opt.label} className="accent-accent"
                      onKeyDown={e => { if (e.key === 'Enter') { e.preventDefault(); e.currentTarget.click(); } }} />
                    {contents}
                  </label>
                ) : (
                  <button type="button" key={j} onClick={() => setAnswer(q.question, opt.label)}
                    className={`${base} ${dialog.answers[q.question] === opt.label ? 'border-accent bg-accent-subtle' : 'border-deepseek-border hover:bg-deepseek-hover'}`}>
                    {contents}
                  </button>
                );
              })}
              {(q.multiSelect || !q.options?.length) && (
                <input type="text" name={`other-${i}`} aria-label={q.multiSelect ? t('chat.otherAnswer') : q.question}
                  placeholder={q.multiSelect ? t('chat.otherAnswer') : t('chat.answerPlaceholder')}
                  {...(!q.multiSelect && { value: dialog.answers[q.question] || '', onChange: (e: React.ChangeEvent<HTMLInputElement>) => setAnswer(q.question, e.target.value) })}
                  autoFocus={i === 0 && !q.options?.length}
                  className="w-full bg-deepseek-input border border-deepseek-border rounded-lg px-3 py-2 text-[13px] text-deepseek-text outline-none focus:border-deepseek-textSecondary/40" />
              )}
            </fieldset>
          ))}
        </div>
        <div className="flex justify-end px-5 pb-4">
          <button type="submit" id="ask-user-submit-btn" className="px-4 py-1.5 text-[13px] text-white bg-accent hover:bg-accent-hover rounded-lg font-medium">Submit</button>
        </div>
      </form>
    </div>
  );
}
