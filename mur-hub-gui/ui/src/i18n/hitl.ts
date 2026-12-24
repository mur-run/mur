// Approval card strings. Kept out of en.ts / zh-TW.ts, which are already past
// the 800-line rule; spread into both tables.

export const hitlEn = {
  "hitl.card.timedOut": "⏱ Timed out — request auto-denied",
  "hitl.card.allowed": "✓ Allowed",
  "hitl.card.denied": "✕ Denied",
  "hitl.card.cancel": "Cancel",
  "hitl.terminal.session": "Allow further input to this terminal",
  "hitl.terminal.scope": "“{button}” means: {label}",
};

export const hitlZhTW: Record<keyof typeof hitlEn, string> = {
  "hitl.card.timedOut": "⏱ 逾時，已自動拒絕",
  "hitl.card.allowed": "✓ 已允許",
  "hitl.card.denied": "✕ 已拒絕",
  "hitl.card.cancel": "取消",
  "hitl.terminal.session": "允許此終端機後續輸入",
  "hitl.terminal.scope": "「{button}」的範圍：{label}",
};
