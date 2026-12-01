import type { Snapshot, TodayTotals } from "../api";
import { fmtEstCost, fmtTokens } from "../format";
import { useT } from "../i18n";

interface Props { snapshot: Snapshot; today: TodayTotals | null }

export default function KpiRow({ snapshot, today }: Props) {
  const t = useT();
  const ready = !!today && today.todayComplete;
  const tokens = !today ? "?" : ready ? fmtTokens(today.todayTokens ?? 0) : t("kpi.computing");
  const est = ready ? fmtEstCost(today.todayCost) : null;
  const tiles: [string, string, string, string?][] = [
    ["open", String(snapshot.sessions.length), t("kpi.openSessions")],
    ["agents", String(snapshot.runningAgents), t("kpi.runningAgents")],
    ["waiting", String(snapshot.waitingCount), t("kpi.waiting"), snapshot.waitingCount > 0 ? "warn" : undefined],
    ["today", tokens, t("kpi.today")],
  ];
  return (
    <div className="kpis">
      {tiles.map(([key, v, l, c]) => (
        <div className="kpi" key={key}>
          <b className={c}>{v}</b>
          {key === "today" && est && <em className="est">{est}</em>}
          <span>{l}</span>
        </div>
      ))}
    </div>
  );
}
