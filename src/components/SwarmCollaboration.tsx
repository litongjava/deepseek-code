import React, { useState, useEffect, useCallback, useRef } from 'react';
import {
  Brain,
  Users,
  Zap,
  Loader2,
  CheckCircle2,
  XCircle,
  Clock,
  ArrowRight,
  Split,
  GitBranch,
  Activity,
  Target,
  Sparkles,
  ChevronDown,
  ChevronUp,
  Play,
  Pause,
  StopCircle
} from 'lucide-react';
import { multiagentWorkflowStream } from '../api';
import { useI18n } from '../hooks/useI18n';

export interface SwarmAgent {
  id: string;
  name: string;
  number?: number;
  role: string;
  state: 'idle' | 'planning' | 'executing' | 'synthesizing' | 'completed' | 'failed';
  progress: number;
  assignedTask?: string;
  color: string;
  icon: string;
  durationMs: number;
  tokensUsed: number;
}

export interface SubTask {
  id: string;
  description?: string;
  step?: 'plan' | 'research' | 'implement' | 'test' | 'review' | 'optimize';
  agentId?: string;
  status: 'pending' | 'in_progress' | 'completed' | 'failed';
  progress: number;
  dependencies: string[];
  output?: string;
}

export interface SwarmSession {
  id: string;
  task: string;
  complexity: number;
  agents: SwarmAgent[];
  subTasks: SubTask[];
  status: 'analyzing' | 'planning' | 'running' | 'paused' | 'completed' | 'failed';
  startTime: number;
  endTime?: number;
  totalDuration: number;
}

const AGENT_ROLES = [
  { role: 'Planner', icon: '🎯', color: '#3B82F6' },
  { role: 'Researcher', icon: '🔍', color: '#8B5CF6' },
  { role: 'Developer', icon: '💻', color: '#10B981' },
  { role: 'Reviewer', icon: '🔎', color: '#F59E0B' },
  { role: 'Writer', icon: '✍️', color: '#EC4899' },
  { role: 'Architect', icon: '🏗️', color: '#06B6D4' },
  { role: 'Analyst', icon: '📊', color: '#F97316' },
  { role: 'Designer', icon: '🎨', color: '#A855F7' },
];

const COMPLEXITY_THRESHOLD = 7;

function generateAgentId(role: string, index: number): string {
  return `${role.toLowerCase()}_${index}`;
}

function analyzeComplexity(task: string): number {
  let score = 0;
  const length = task.length;
  if (length > 100) score += 2;
  else if (length > 50) score += 1;

  const complexKeywords = ['implement', 'build', 'create', 'design', 'architecture', 'refactor', 'optimize', 'integrate', 'deploy', 'migrate', 'system', 'pipeline', 'workflow', 'automation'];
  const lowerTask = task.toLowerCase();
  for (const keyword of complexKeywords) {
    if (lowerTask.includes(keyword)) score += 1;
  }

  const questionMarks = (task.match(/\?/g) || []).length;
  score += Math.min(questionMarks, 3);

  const andCount = (task.match(/\band\b/gi) || []).length;
  const plusCount = (task.match(/\+/g) || []).length;
  score += Math.min(andCount + plusCount, 4);

  return Math.min(score, 10);
}

function splitTask(task: string, complexity: number): SubTask[] {
  const subTasks: SubTask[] = [];
  const baseId = `task_${Date.now()}`;

  subTasks.push({
    id: `${baseId}_plan`,
    step: 'plan',
    status: 'pending' as const,
    progress: 0,
    dependencies: [],
  });

  if (complexity >= 5) {
    subTasks.push({
      id: `${baseId}_research`,
      step: 'research',
      status: 'pending' as const,
      progress: 0,
      dependencies: [`${baseId}_plan`],
    });
  }

  subTasks.push({
    id: `${baseId}_implement`,
    step: 'implement',
    status: 'pending' as const,
    progress: 0,
    dependencies: complexity >= 5 ? [`${baseId}_plan`, `${baseId}_research`] : [`${baseId}_plan`],
  });

  if (complexity >= 6) {
    subTasks.push({
      id: `${baseId}_test`,
      step: 'test',
      status: 'pending' as const,
      progress: 0,
      dependencies: [`${baseId}_implement`],
    });
  }

  subTasks.push({
    id: `${baseId}_review`,
    step: 'review',
    status: 'pending' as const,
    progress: 0,
    dependencies: complexity >= 6 ? [`${baseId}_test`] : [`${baseId}_implement`],
  });

  if (complexity >= 8) {
    subTasks.push({
      id: `${baseId}_optimize`,
      step: 'optimize',
      status: 'pending' as const,
      progress: 0,
      dependencies: [`${baseId}_review`],
    });
  }

  return subTasks;
}

function assignAgents(subTasks: SubTask[], complexity: number): SwarmAgent[] {
  const agentCount = Math.min(Math.max(complexity, 3), AGENT_ROLES.length);
  const agents: SwarmAgent[] = [];

  for (let i = 0; i < agentCount; i++) {
    const roleConfig = AGENT_ROLES[i % AGENT_ROLES.length];
    agents.push({
      id: generateAgentId(roleConfig.role, i),
      name: `${roleConfig.role} #${i + 1}`,
      number: i + 1,
      role: roleConfig.role,
      state: 'idle' as const,
      progress: 0,
      color: roleConfig.color,
      icon: roleConfig.icon,
      durationMs: 0,
      tokensUsed: 0,
    });
  }

  for (let i = 0; i < subTasks.length; i++) {
    const agentIndex = i % agentCount;
    subTasks[i].agentId = agents[agentIndex].id;
  }

  return agents;
}

function agentLabel(agent: SwarmAgent, t: ReturnType<typeof useI18n>['t']) {
  return agent.number === undefined ? t('agentPanels.swarm.single') : t('agentPanels.swarm.agentName', {
    role: t(`agentPanels.swarm.roles.${agent.role}`), number: agent.number,
  });
}

const AgentNode: React.FC<{ agent: SwarmAgent; isExpanded: boolean }> = ({ agent, isExpanded }) => {
  const { t, locale } = useI18n();
  const stateColors: Record<string, string> = {
    idle: 'bg-gray-500',
    planning: 'bg-blue-500',
    executing: 'bg-green-500',
    synthesizing: 'bg-purple-500',
    completed: 'bg-emerald-500',
    failed: 'bg-red-500',
  };

  const stateKeys: Record<SwarmAgent['state'], string> = {
    idle: 'agentPanels.swarm.idle',
    planning: 'agentPanels.swarm.planning',
    executing: 'agentPanels.swarm.executing',
    synthesizing: 'agentPanels.swarm.synthesizing',
    completed: 'trace.statusCompleted',
    failed: 'trace.statusFailed',
  };

  return (
    <div
      className="relative rounded-xl border transition-all duration-300 overflow-hidden"
      style={{
        borderColor: `${agent.color}40`,
        backgroundColor: `${agent.color}08`,
      }}
    >
      <div className="p-3">
        <div className="flex items-center gap-2">
          <span className="text-lg">{agent.icon}</span>
          <div className="flex-1 min-w-0">
            <div className="flex items-center gap-2">
              <span className="text-[13px] font-medium text-deepseek-text truncate">
                {agentLabel(agent, t)}
              </span>
              <span className={`w-2 h-2 rounded-full ${stateColors[agent.state]} ${agent.state === 'executing' ? 'animate-pulse' : ''}`} />
            </div>
            <div className="text-[11px] text-deepseek-textSecondary mt-0.5">
              {t(stateKeys[agent.state])}
            </div>
          </div>
        </div>

        {agent.assignedTask && (
          <div className="mt-2 px-2 py-1 rounded bg-black/10 dark:bg-white/5">
            <div className="text-[11px] text-deepseek-textSecondary truncate">
              {agent.assignedTask}
            </div>
          </div>
        )}

        {agent.state !== 'idle' && agent.state !== 'completed' && agent.state !== 'failed' && (
          <div className="mt-2">
            <div className="h-1 rounded-full bg-deepseek-border overflow-hidden">
              <div
                className="h-full rounded-full transition-all duration-500"
                style={{ width: `${agent.progress}%`, backgroundColor: agent.color }}
              />
            </div>
            <div className="text-[10px] text-deepseek-textSecondary mt-1 text-right">
              {t('adminPages.dashboard.percent', { value: Math.round(agent.progress) })}
            </div>
          </div>
        )}

        {isExpanded && (
          <div className="mt-2 pt-2 border-t border-deepseek-border/50">
            <div className="grid grid-cols-2 gap-2 text-[11px]">
              <div className="text-deepseek-textSecondary">
                <span className="text-deepseek-text">{t('trace.duration')}</span>
                <div>{agent.durationMs > 0 ? t('motion.seconds', { seconds: (agent.durationMs / 1000).toLocaleString(locale, { minimumFractionDigits: 1, maximumFractionDigits: 1 }) }) : '-'}</div>
              </div>
              <div className="text-deepseek-textSecondary">
                <span className="text-deepseek-text">{t('trace.tokens')}</span>
                <div>{agent.tokensUsed > 0 ? agent.tokensUsed.toLocaleString(locale) : '-'}</div>
              </div>
            </div>
          </div>
        )}
      </div>
    </div>
  );
};

const TaskNode: React.FC<{ task: SubTask; agents: SwarmAgent[] }> = ({ task, agents }) => {
  const { t } = useI18n();
  const statusIcons: Record<string, React.ReactNode> = {
    pending: <Clock size={12} className="text-gray-400" />,
    in_progress: <Loader2 size={12} className="text-blue-400 animate-spin" />,
    completed: <CheckCircle2 size={12} className="text-emerald-400" />,
    failed: <XCircle size={12} className="text-red-400" />,
  };

  const assignedAgent = task.agentId ? agents.find(a => a.id === task.agentId) : null;

  return (
    <div className="flex items-center gap-2 px-3 py-2 rounded-lg bg-deepseek-hover/50">
      {statusIcons[task.status]}
      <div className="flex-1 min-w-0">
        <div className="text-[12px] text-deepseek-text truncate">{task.step ? t(`agentPanels.swarm.steps.${task.step}`) : task.description}</div>
        {assignedAgent && (
          <div className="text-[10px] text-deepseek-textSecondary mt-0.5 flex items-center gap-1">
            <span>{assignedAgent.icon}</span>
            <span>{agentLabel(assignedAgent, t)}</span>
          </div>
        )}
      </div>
      {task.dependencies.length > 0 && (
        <div className="flex items-center gap-1">
          <GitBranch size={10} className="text-deepseek-textSecondary" />
          <span className="text-[10px] text-deepseek-textSecondary">{task.dependencies.length}</span>
        </div>
      )}
    </div>
  );
};

const SwarmVisualization: React.FC<{ agents: SwarmAgent[] }> = ({ agents }) => {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const animationRef = useRef<number | undefined>(undefined);
  const particlesRef = useRef<Array<{ x: number; y: number; vx: number; vy: number; targetX: number; targetY: number; color: string; life: number }>>([]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;

    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const resize = () => {
      const rect = canvas.parentElement?.getBoundingClientRect();
      if (rect) {
        canvas.width = rect.width;
        canvas.height = rect.height;
      }
    };
    resize();
    window.addEventListener('resize', resize);

    const activeAgents = agents.filter(a => a.state === 'executing' || a.state === 'planning' || a.state === 'synthesizing');

    particlesRef.current = activeAgents.map(agent => {
      const angle = Math.random() * Math.PI * 2;
      const radius = 30 + Math.random() * 50;
      const cx = canvas.width / 2;
      const cy = canvas.height / 2;
      return {
        x: cx + Math.cos(angle) * radius,
        y: cy + Math.sin(angle) * radius,
        vx: (Math.random() - 0.5) * 0.5,
        vy: (Math.random() - 0.5) * 0.5,
        targetX: cx + Math.cos(angle) * radius,
        targetY: cy + Math.sin(angle) * radius,
        color: agent.color,
        life: 1,
      };
    });

    const animate = () => {
      ctx.clearRect(0, 0, canvas.width, canvas.height);
      const cx = canvas.width / 2;
      const cy = canvas.height / 2;

      for (const p of particlesRef.current) {
        p.x += p.vx + (p.targetX - p.x) * 0.02;
        p.y += p.vy + (p.targetY - p.y) * 0.02;
        p.vx += (Math.random() - 0.5) * 0.1;
        p.vy += (Math.random() - 0.5) * 0.1;
        p.vx *= 0.95;
        p.vy *= 0.95;

        ctx.beginPath();
        ctx.arc(p.x, p.y, 3, 0, Math.PI * 2);
        ctx.fillStyle = p.color + '80';
        ctx.fill();

        ctx.beginPath();
        ctx.moveTo(p.x, p.y);
        ctx.lineTo(cx, cy);
        ctx.strokeStyle = p.color + '20';
        ctx.lineWidth = 1;
        ctx.stroke();
      }

      ctx.beginPath();
      ctx.arc(cx, cy, 8, 0, Math.PI * 2);
      ctx.fillStyle = '#3B82F6';
      ctx.fill();
      ctx.beginPath();
      ctx.arc(cx, cy, 12, 0, Math.PI * 2);
      ctx.strokeStyle = '#3B82F640';
      ctx.lineWidth = 2;
      ctx.stroke();

      animationRef.current = requestAnimationFrame(animate);
    };

    animate();

    return () => {
      window.removeEventListener('resize', resize);
      if (animationRef.current) cancelAnimationFrame(animationRef.current);
    };
  }, [agents]);

  return (
    <canvas
      ref={canvasRef}
      className="w-full h-32 rounded-lg"
      style={{ backgroundColor: 'transparent' }}
    />
  );
};

const SwarmCollaboration: React.FC = () => {
  const { t, locale } = useI18n();
  const [inputTask, setInputTask] = useState('');
  const [session, setSession] = useState<SwarmSession | null>(null);
  const [isAnalyzing, setIsAnalyzing] = useState(false);
  const [expandedAgents, setExpandedAgents] = useState<Set<string>>(new Set());
  const [showVisualization, setShowVisualization] = useState(true);
  const [isPaused, setIsPaused] = useState(false);
  const intervalRef = useRef<ReturnType<typeof setInterval> | undefined>(undefined);

  const handleAnalyzeTask = useCallback(async () => {
    if (!inputTask.trim()) return;

    console.log('[Swarm] ========== Task Analysis Start ==========');
    console.log('[Swarm] Input task:', inputTask);
    setIsAnalyzing(true);
    await new Promise(resolve => setTimeout(resolve, 1000));

    const complexity = analyzeComplexity(inputTask);
    console.log('[Swarm] Complexity analysis result:', complexity);
    console.log('[Swarm] COMPLEXITY_THRESHOLD:', COMPLEXITY_THRESHOLD);
    console.log('[Swarm] Will use swarm mode:', complexity >= COMPLEXITY_THRESHOLD);
    const isComplex = complexity >= COMPLEXITY_THRESHOLD;

    const subTasks: SubTask[] = isComplex ? splitTask(inputTask, complexity) : [{
      id: `task_${Date.now()}`,
      description: inputTask,
      status: 'pending' as const,
      progress: 0,
      dependencies: [],
    }];

    console.log('[Swarm] Sub-tasks generated:', subTasks.length);
    subTasks.forEach((st, i) => {
      console.log(`[Swarm]   Sub-task [${i}]: ${st.description ?? st.step} (deps: ${st.dependencies.join(', ') || 'none'})`);
    });

    const agents: SwarmAgent[] = isComplex ? assignAgents(subTasks, complexity) : [{
      id: 'single_agent',
      name: 'Single Agent',
      role: 'General',
      state: 'idle' as const,
      progress: 0,
      color: '#3B82F6',
      icon: '🤖',
      durationMs: 0,
      tokensUsed: 0,
    }];

    console.log('[Swarm] Agents assigned:', agents.length);
    agents.forEach((agent, i) => {
      console.log(`[Swarm]   Agent [${i}]: ${agent.name} (${agent.role}) - color: ${agent.color}`);
    });

    const newSession: SwarmSession = {
      id: `session_${Date.now()}`,
      task: inputTask,
      complexity,
      agents,
      subTasks,
      status: 'planning',
      startTime: Date.now(),
      totalDuration: 0,
    };

    console.log('[Swarm] Session created:', newSession.id);
    console.log('[Swarm] ========== Task Analysis Complete ==========');
    setSession(newSession);
    setIsAnalyzing(false);
  }, [inputTask]);

  const handleStartSwarm = useCallback(async () => {
    if (!session) return;

    setSession(prev => prev ? { ...prev, status: 'running' } : null);

    const abortController = new AbortController();

    const agentMap = new Map<string, SwarmAgent>();
    session.agents.forEach(a => agentMap.set(a.id, a));

    multiagentWorkflowStream(
      session.task,
      undefined,
      '',
      (event) => {
        const eventType = event.type as string;
        const agentRole = event.agent_role as string | undefined;
        const phase = event.phase as string | undefined;
        const taskId = event.task_id as string | undefined;
        const message = event.message as string;
        const text = event.text as string | undefined;
        const data = event.data as any;

        if (eventType === 'agent_phase') {
          setSession(prev => {
            if (!prev) return prev;
            const updatedAgents = prev.agents.map(a => {
              if (agentRole && a.role === agentRole) {
                const newState: SwarmAgent['state'] = phase === 'execution' ? 'executing' :
                  phase === 'synthesizing' ? 'synthesizing' :
                  phase === 'complete' ? 'completed' :
                  'planning';
                return { ...a, state: newState, assignedTask: message };
              }
              return a;
            });
            return { ...prev, agents: updatedAgents };
          });
        } else if (eventType === 'agent_task_start' && taskId && data) {
          setSession(prev => {
            if (!prev) return prev;
            const agentId = `agent_${data.agent_role?.toString().toLowerCase() || taskId}`;
            const existingAgent = prev.agents.find(a => a.role === data.agent_role || a.id === agentId);
            const subTaskId = taskId;

            let newSubTasks = prev.subTasks.map(st =>
              st.id === subTaskId ? { ...st, status: 'in_progress' as const, agentId: existingAgent?.id } : st
            );

            const hasSubTask = newSubTasks.some(st => st.id === subTaskId);
            if (!hasSubTask) {
              newSubTasks = [...newSubTasks, {
                id: subTaskId,
                description: data.task_name || message,
                agentId: existingAgent?.id,
                status: 'in_progress' as const,
                progress: 0,
                dependencies: data.dependencies || [],
              }];
            }

            let newAgents = prev.agents.map(a => {
              if (existingAgent && a.id === existingAgent.id) {
                return { ...a, state: 'executing' as const, assignedTask: data.task_name || message };
              }
              return a;
            });

            return { ...prev, agents: newAgents, subTasks: newSubTasks };
          });
        } else if (eventType === 'agent_task_done' && taskId && data) {
          setSession(prev => {
            if (!prev) return prev;
            const newSubTasks = prev.subTasks.map(st =>
              st.id === taskId ? { ...st, status: 'completed' as const, progress: 100, output: data.output || text } : st
            );

            const newAgents = prev.agents.map(a => {
              if (a.assignedTask === data.task_name || a.id === newSubTasks.find(st => st.id === taskId)?.agentId) {
                return {
                  ...a,
                  state: 'completed' as const,
                  progress: 100,
                  durationMs: data.duration_ms || a.durationMs,
                  tokensUsed: a.tokensUsed + (data.output?.length || 0) / 4,
                };
              }
              return a;
            });

            return { ...prev, agents: newAgents, subTasks: newSubTasks };
          });
        } else if (eventType === 'agent_task_failed' && taskId) {
          setSession(prev => {
            if (!prev) return prev;
            const newSubTasks = prev.subTasks.map(st =>
              st.id === taskId ? { ...st, status: 'failed' as const } : st
            );
            return { ...prev, subTasks: newSubTasks };
          });
        } else if (eventType === 'agent_output' && text) {
          setSession(prev => {
            if (!prev) return prev;
            const lastSubTask = prev.subTasks[prev.subTasks.length - 1];
            if (lastSubTask) {
              const newSubTasks = prev.subTasks.map((st, i) =>
                i === prev.subTasks.length - 1
                  ? { ...st, output: (st.output || '') + '\n' + text }
                  : st
              );
              return { ...prev, subTasks: newSubTasks };
            }
            return prev;
          });
        } else if (eventType === 'agent_error') {
          console.error('[Swarm] Agent error:', message);
        }
      },
      () => {
        setSession(prev => prev ? {
          ...prev,
          status: 'completed',
          endTime: Date.now(),
          totalDuration: Date.now() - prev.startTime,
          agents: prev.agents.map(a => ({ ...a, state: 'completed' as const, progress: 100 })),
          subTasks: prev.subTasks.map(st => ({ ...st, status: 'completed' as const, progress: 100 })),
        } : null);
        setIsPaused(false);
      },
      (error) => {
        console.error('[Swarm] Stream error:', error);
        setSession(prev => prev ? { ...prev, status: 'failed' } : null);
      },
      abortController.signal,
    );
  }, [session]);

  const handlePauseSwarm = useCallback(() => {
    setIsPaused(prev => !prev);
    if (intervalRef.current) {
      clearInterval(intervalRef.current);
      intervalRef.current = undefined;
    }
    if (!isPaused) {
      handleStartSwarm();
    }
  }, [isPaused, handleStartSwarm]);

  const handleStopSwarm = useCallback(() => {
    if (intervalRef.current) {
      clearInterval(intervalRef.current);
      intervalRef.current = undefined;
    }
    setSession(prev => prev ? { ...prev, status: 'completed' as const } : null);
    setIsPaused(false);
  }, []);

  useEffect(() => {
    return () => {
      if (intervalRef.current) clearInterval(intervalRef.current);
    };
  }, []);

  const toggleAgentExpand = useCallback((agentId: string) => {
    setExpandedAgents(prev => {
      const next = new Set(prev);
      if (next.has(agentId)) next.delete(agentId);
      else next.add(agentId);
      return next;
    });
  }, []);

  const completedAgents = session?.agents.filter(a => a.state === 'completed').length || 0;
  const totalAgents = session?.agents.length || 0;
  const progressPercent = totalAgents > 0 ? (completedAgents / totalAgents) * 100 : 0;

  return (
    <div className="flex flex-col h-full bg-deepseek-bg">
      <div className="flex-shrink-0 p-4 border-b border-deepseek-border">
        <div className="flex items-center gap-2 mb-3">
          <Users size={18} className="text-accent" />
          <h2 className="text-[15px] font-semibold text-deepseek-text">{t('agentPanels.swarm.title')}</h2>
          <Sparkles size={14} className="text-deepseek-textSecondary ml-auto" />
        </div>

        <div className="relative">
          <textarea
            value={inputTask}
            onChange={(e) => setInputTask(e.target.value)}
            placeholder={t('agentPanels.swarm.placeholder')}
            className="field-control w-full text-[13px] resize-none"
            rows={3}
            disabled={!!session && session.status === 'running'}
          />
          <div className="flex items-center justify-between mt-2">
            <div className="flex items-center gap-2">
              <Brain size={14} className="text-deepseek-textSecondary" />
              <span className="text-[11px] text-deepseek-textSecondary">
                {isAnalyzing ? t('agentPanels.swarm.analyzingComplexity') : inputTask
                  ? t('agentPanels.swarm.complexityScore', { score: analyzeComplexity(inputTask), max: 10 })
                  : t('agentPanels.swarm.enterTask', { action: t('agentPanels.swarm.analyze') })}
              </span>
            </div>
            {!session || session.status === 'completed' || session.status === 'failed' ? (
              <button
                onClick={handleAnalyzeTask}
                disabled={!inputTask.trim() || isAnalyzing}
                className="btn btn-primary gap-1.5 text-[12px]"
              >
                {isAnalyzing ? <Loader2 size={14} className="animate-spin" /> : <Zap size={14} />}
                {t(isAnalyzing ? 'agentPanels.swarm.analyzing' : 'agentPanels.swarm.analyze')}
              </button>
            ) : (
              <div className="flex items-center gap-1.5">
                {session.status === 'running' && (
                  <>
                    <button
                      onClick={handlePauseSwarm}
                      className="p-1.5 text-deepseek-textSecondary hover:text-deepseek-text hover:bg-deepseek-hover rounded-md transition-colors"
                      title={t(isPaused ? 'agentPanels.swarm.resume' : 'agentPanels.swarm.pause')}
                    >
                      {isPaused ? <Play size={14} /> : <Pause size={14} />}
                    </button>
                    <button
                      onClick={handleStopSwarm}
                      className="p-1.5 text-red-400 hover:text-red-300 hover:bg-red-500/10 rounded-md transition-colors"
                      title={t('chat.stop')}
                    >
                      <StopCircle size={14} />
                    </button>
                  </>
                )}
                {session.status === 'planning' && (
                  <button
                    onClick={handleStartSwarm}
                    className="btn btn-primary gap-1.5 text-[12px]"
                  >
                    <Play size={14} />
                    {t('agentPanels.swarm.start')}
                  </button>
                )}
              </div>
            )}
          </div>
        </div>
      </div>

      {session && (
        <div className="flex-1 overflow-y-auto">
          <div className="p-4 space-y-4">
            <div className="flex items-center justify-between px-1">
              <div className="flex items-center gap-3">
                <div className="flex items-center gap-1.5">
                  <Target size={14} className="text-accent" />
                  <span className="text-[12px] text-deepseek-text">{t('agentPanels.swarm.complexity')}</span>
                </div>
                <div className="flex items-center gap-1">
                  {Array.from({ length: 10 }).map((_, i) => (
                    <div
                      key={i}
                      className="w-2 h-2 rounded-full transition-colors"
                      style={{
                        backgroundColor: i < session.complexity ? '#3B82F6' : 'rgba(107, 114, 128, 0.2)',
                      }}
                    />
                  ))}
                </div>
                <span className="text-[12px] font-medium text-accent">{t('agentPanels.swarm.score', { score: session.complexity, max: 10 })}</span>
              </div>
              <div className="flex items-center gap-1.5">
                <Activity size={14} className="text-deepseek-textSecondary" />
                <span className="text-[12px] text-deepseek-textSecondary">
                  {t('agentPanels.swarm.agentsDone', { done: completedAgents, total: totalAgents })}
                </span>
              </div>
            </div>

            <div className="h-1 rounded-full bg-deepseek-border overflow-hidden">
              <div
                className="h-full rounded-full bg-gradient-to-r from-[#3B82F6] to-[#10B981] transition-all duration-500"
                style={{ width: `${progressPercent}%` }}
              />
            </div>

            {showVisualization && session.status === 'running' && (
              <div className="rounded-lg border border-deepseek-border overflow-hidden">
                <SwarmVisualization agents={session.agents} />
              </div>
            )}

            <div>
              <button
                onClick={() => setShowVisualization(prev => !prev)}
                className="flex items-center gap-1.5 text-[12px] text-deepseek-textSecondary hover:text-deepseek-text transition-colors mb-2"
              >
                {showVisualization ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
                {t(showVisualization ? 'agentPanels.swarm.hideAgents' : 'agentPanels.swarm.showAgents', { count: totalAgents })}
              </button>
              {showVisualization && (
                <div className="grid grid-cols-2 gap-2">
                  {session.agents.map(agent => (
                    <div
                      key={agent.id}
                      onClick={() => toggleAgentExpand(agent.id)}
                      className="cursor-pointer"
                    >
                      <AgentNode agent={agent} isExpanded={expandedAgents.has(agent.id)} />
                    </div>
                  ))}
                </div>
              )}
            </div>

            {session.subTasks.length > 1 && (
              <div>
                <div className="flex items-center gap-1.5 mb-2">
                  <Split size={14} className="text-deepseek-textSecondary" />
                  <span className="text-[12px] font-medium text-deepseek-text">{t('agentPanels.swarm.breakdown', { count: session.subTasks.length })}</span>
                </div>
                <div className="space-y-1">
                  {session.subTasks.map((task, index) => (
                    <div key={task.id} className="relative">
                      {index > 0 && (
                        <div className="absolute left-4 -top-1 w-px h-1 bg-deepseek-border" />
                      )}
                      <TaskNode task={task} agents={session.agents} />
                    </div>
                  ))}
                </div>
              </div>
            )}

            {session.status === 'completed' && (
              <div className="p-3 rounded-lg bg-emerald-500/10 border border-emerald-500/20">
                <div className="flex items-center gap-2">
                  <CheckCircle2 size={16} className="text-emerald-400" />
                  <span className="text-[13px] font-medium text-emerald-400">{t('agentPanels.swarm.complete')}</span>
                </div>
                <div className="mt-2 text-[12px] text-deepseek-textSecondary">
                  {t('agentPanels.swarm.summary', {
                    seconds: (((session.endTime || Date.now()) - session.startTime) / 1000).toLocaleString(locale),
                    agents: totalAgents,
                    tokens: session.agents.reduce((sum, a) => sum + a.tokensUsed, 0).toLocaleString(locale),
                  })}
                </div>
              </div>
            )}
          </div>
        </div>
      )}

      {!session && !isAnalyzing && (
        <div className="flex-1 flex items-center justify-center p-6">
          <div className="text-center max-w-xs">
            <div className="w-16 h-16 mx-auto mb-4 rounded-full bg-deepseek-hover flex items-center justify-center">
              <Users size={28} className="text-accent" />
            </div>
            <h3 className="text-[14px] font-medium text-deepseek-text mb-2">{t('agentPanels.swarm.title')}</h3>
            <p className="text-[12px] text-deepseek-textSecondary leading-relaxed">
              {t('agentPanels.swarm.emptyHint')}
            </p>
            <div className="mt-4 space-y-2 text-left">
              {['analysis', 'subtasks', 'parallel', 'progress'].map(feature => (
                <div key={feature} className="flex items-center gap-2 text-[11px] text-deepseek-textSecondary">
                  <ArrowRight size={12} className="text-accent" />
                  <span>{t(`agentPanels.swarm.features.${feature}`)}</span>
                </div>
              ))}
            </div>
          </div>
        </div>
      )}
    </div>
  );
};

export default SwarmCollaboration;
