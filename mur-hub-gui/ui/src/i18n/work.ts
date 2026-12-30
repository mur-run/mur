// Risk tiers and fleet row strings. Kept out of en.ts / zh-TW.ts, which are
// already past the 800-line rule; spread into both tables.

export const workEn = {
  "risk.read": "Read only",
  "risk.write": "Writes files",
  "risk.networkEgress": "Network",
  "risk.spend": "Spends money",
  "risk.destructive": "Destructive",
  "risk.privileged": "Privileged",
  "fleet.rowJob": "1 active job",
  "fleet.rowJobs": "{count} active jobs",
};

export const workZhTW: Record<keyof typeof workEn, string> = {
  "risk.read": "唯讀",
  "risk.write": "寫入檔案",
  "risk.networkEgress": "連網",
  "risk.spend": "會花錢",
  "risk.destructive": "破壞性",
  "risk.privileged": "特權操作",
  "fleet.rowJob": "1 個進行中的工作",
  "fleet.rowJobs": "{count} 個進行中的工作",
};
