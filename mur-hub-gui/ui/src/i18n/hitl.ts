// Approval card strings. Kept out of en.ts / zh-TW.ts, which are already past
// the 800-line rule; spread into both tables.

export const hitlEn = {
  "hitl.card.allowed": "✓ Allowed",
  "hitl.card.denied": "✕ Denied",
  "hitl.card.cancel": "Cancel",
  "hitl.stepNote": "The workflow calls this step: {note}",
  "hitl.unsaid": "This request does not say what it would run, so it can only be denied.",
  "hitl.terminal.session": "Allow further input to this terminal",
  "hitl.terminal.scope": "“{button}” means: {label}",
};

export const hitlZhTW: Record<keyof typeof hitlEn, string> = {
  "hitl.card.allowed": "✓ 已允許",
  "hitl.card.denied": "✕ 已拒絕",
  "hitl.card.cancel": "取消",
  "hitl.stepNote": "這個 workflow 對此步驟的說明：{note}",
  "hitl.unsaid": "這個請求沒有說明會執行什麼，所以只能拒絕。",
  "hitl.terminal.session": "允許此終端機後續輸入",
  "hitl.terminal.scope": "「{button}」的範圍：{label}",
};
