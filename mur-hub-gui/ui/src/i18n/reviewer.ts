// Approval reviewer strings. Kept out of en.ts / zh-TW.ts, which are already
// past the 800-line rule; spread into both tables.

export const reviewerEn = {
  "reviewer.title": "Approval reviewer",
  "reviewer.note": "A model that can approve deleting files inside the turn's own working copy, when that is what you asked for. Everything else still asks you. It receives your messages and the command; a cloud model receives them off this machine.",
  "reviewer.mode.off": "Off — you approve everything",
  "reviewer.mode.shadow": "Shadow — records what it would do, you still approve",
  "reviewer.mode.on": "On — may approve these deletes",
  "reviewer.saved": "Saved. A chat that is already open keeps its old mode until you open a new one.",
  "reviewer.model": "Model: {model}",
  "reviewer.onBlocked": "On is not available: {why}",
  "reviewer.tripped": "Stopped since {at}, after an undo, a denial or repeated failures. It will not run again for this agent with this model.",
  "reviewer.logError": "Stopped: the record of its decisions cannot be read, so what it approved is unknown. {why}",
  "reviewer.releases": "Approved by the reviewer",
  "reviewer.none": "Nothing so far.",
  "reviewer.undo": "Undo",
  "reviewer.undoConfirm": "Undo and stop the reviewer",
  "reviewer.turnUndo": "The turn has ended. To undo all of it:",
  "reviewer.noUndo": "Cannot be undone from here: {why}",
  "reviewer.notRestorable": "Undo leaves this file alone: {file}",
} as const;

export const reviewerZhTW: Record<keyof typeof reviewerEn, string> = {
  "reviewer.title": "核准審查模型",
  "reviewer.note": "這個模型可以替你核准刪除檔案，但只限這一回合自己的工作副本，而且要是你要求刪的。其他操作照樣會問你。它會收到你的訊息和指令；選雲端模型，這些內容就會離開這台電腦。",
  "reviewer.mode.off": "關閉 — 全部由你核准",
  "reviewer.mode.shadow": "影子 — 只記錄它會怎麼判斷，仍由你核准",
  "reviewer.mode.on": "開啟 — 可以核准這類刪除",
  "reviewer.saved": "已儲存。已經開著的對話會沿用舊模式，開新對話才會生效。",
  "reviewer.model": "模型：{model}",
  "reviewer.onBlocked": "目前不能開啟：{why}",
  "reviewer.tripped": "已在 {at} 停用，原因是復原、拒絕或連續失敗。這個 Agent 搭配這個模型不會再啟用審查。",
  "reviewer.logError": "已停用：讀不到決定紀錄，所以不知道它核准過什麼。{why}",
  "reviewer.releases": "審查模型核准過的操作",
  "reviewer.none": "目前沒有。",
  "reviewer.undo": "復原",
  "reviewer.undoConfirm": "確定復原並停用審查",
  "reviewer.turnUndo": "這一回合已經結束，要整回合一起復原：",
  "reviewer.noUndo": "無法從這裡復原：{why}",
  "reviewer.notRestorable": "復原時不會動到這個檔案：{file}",
};
