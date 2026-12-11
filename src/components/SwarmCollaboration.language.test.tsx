import { render, screen } from '@testing-library/react';
import { expect, it } from 'vitest';
import { useUIStore } from '../stores/useUIStore';
import SwarmCollaboration from './SwarmCollaboration';

it.each([
  ['ja-JP', 'タスクを入力して「分析と計画」を選択してください。'],
  ['ar-SA', 'أدخل مهمة ثم اختر «التحليل والتخطيط».'],
])('renders the complete empty-task instruction in %s', (language, instruction) => {
  useUIStore.getState().setLanguage(language);
  render(<SwarmCollaboration />);
  expect(screen.getByText(instruction)).toBeVisible();
});
