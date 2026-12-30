import { expect, it } from "vitest";
import { translate } from "../../i18n";
import { fleetSubtitle } from "./fleetRow";

const t = (k: Parameters<typeof translate>[1], v?: Record<string, string | number>) => translate("en", k, v);

it("writes active jobs in words, and nothing when there are none", () => {
  expect(fleetSubtitle({ member_count: 4, active_jobs: 2 }, t)).toBe("4 members · 2 active jobs");
  expect(fleetSubtitle({ member_count: 5, active_jobs: 1 }, t)).toBe("5 members · 1 active job");
  expect(fleetSubtitle({ member_count: 3, active_jobs: 0 }, t)).toBe("3 members");
});
