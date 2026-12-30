import { describe, expect, it } from "vitest";
import { translate } from "../../i18n";
import { isHighRisk, riskLabel } from "./risk";

const t = (k: Parameters<typeof translate>[1]) => translate("en", k);

describe("risk tier on an approval card", () => {
  // The six `RiskTier` values as mur-common serializes them.
  it.each([
    ["read", "Read only", false],
    ["write", "Writes files", false],
    ["network-egress", "Network", false],
    ["spend", "Spends money", false],
    ["destructive", "Destructive", true],
    ["privileged", "Privileged", true],
  ])("%s", (tier, label, high) => {
    expect(riskLabel(tier, t)).toBe(label);
    expect(isHighRisk(tier)).toBe(high);
  });

  it("shows a tier it does not know instead of hiding it", () => {
    expect(riskLabel("quantum", t)).toBe("quantum");
  });
});
