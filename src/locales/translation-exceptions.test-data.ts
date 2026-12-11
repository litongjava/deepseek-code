// Exact labels, never substrings: a brand or shortcut in a sentence does not exempt the sentence.
export const invariantLabels = new Set([
  'Alipay', 'Anthropic', 'API', 'API URL', 'Clawparrot', 'DeepSeek', 'DeepSeek Code', 'DingTalk', 'Feishu',
  'GitHub', 'IDE', 'JSON', 'Lark Bridge', 'Markdown', 'MCP', 'OK', 'Remotion Studio', 'Shell',
  'Top K', 'Top P', 'TTFT', 'URL', 'Webhook URL', 'WeChat', 'brush', 'cron',
  'Magic Docs', '中文', 'English', '{count}K', '{count}M', '{value} MB', '{fps} fps', '{seconds} s',
]);

// Cognates are language-specific: e.g. French “Messages” is not a Japanese translation.
const spanish = ['Error', 'No', 'Terminal', 'General', 'Plan', 'Popular', 'Avatar', 'Audio', 'Personal', 'Total'];
export const sharedSpellings: Record<string, readonly string[]> = {
  'de-DE': ['System', 'Standard', 'Marketing', 'Design', 'Code', 'Agent', 'Chats', 'Browser', 'Terminal', 'Screenshot', 'Name', 'Inspiration', 'Text', 'Schema', 'Timing', 'Status', 'Administrator', 'Trends', 'Layout', 'Avatar', 'Video', 'Audio', 'Desktop', 'Designer', 'Token (optional)', '{message} Details: {detail}'],
  'es-419': [...spanish, 'Video'],
  'es-ES': spanish,
  'fr-FR': ['Compact', 'Standard', 'Code', 'Agent', 'Description', 'Sans', 'Quota', 'Communication', 'Conversations', 'Instructions', 'Inspiration', 'Mode', 'configuration', 'Suggestions', 'Conversation', 'Image', 'Effort', 'Source', 'Assistant', 'Messages', 'Plan', 'Importance', '{n} minutes', 'Note', 'Administration', 'Quota (USD)', 'Styles', 'Badge', 'Avatar', 'Prototype', 'Audio', 'Mobile', 'Agents', 'Port', 'Total', 'Arguments', 'Configuration'],
  'id-ID': ['Terminal', 'Mode', 'Model', 'Status', 'Administrator', 'Avatar', 'Minimal', 'Video', 'Audio', 'Desktop', 'Platform', 'Total'],
  'it-IT': ['Standard', 'Marketing', 'Auto', 'Sans', 'Quota', 'Schema', 'Quota (USD)', 'Avatar', 'Video', 'Audio', 'Mobile', 'Desktop', 'Scenario', 'Designer'],
  'nl-NL': ['Conflict', 'Compact', 'Marketing', 'Code', 'Project', 'Browser', 'Terminal', 'Prompts', 'Protocol', '{count} chats', '1 chat', 'Model', 'Schema', 'Status', 'Tokens', 'Context —', 'Plan', 'Dashboard', 'Trends', 'Item', 'Codes: {count}', 'Avatar', 'Prototype', 'Video', 'Audio', 'Product', 'Filters', 'Scenario', 'Platform', 'Frames: {count}', 'tokens', 'Planner', 'Architect', 'Planning', '{message} Details: {detail}'],
  'pl-PL': ['Model', 'Status', 'Plan', 'Administrator', 'Audio', 'Port'],
  'pt-BR': ['Marketing', 'Status', 'Popular', 'Item', 'Total', 'Designer'],
  'tr-TR': ['Video'],
};
