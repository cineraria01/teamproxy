export type PoolId = "claude" | "codex" | "agy" | "grok" | "cursor";

export interface PoolMeta {
  id: PoolId;
  title: string;
  command: string;
  configFile: string;
  fallbackConfigFile?: string;
  defaultPort: number;
  icon: string;
  hasThirdGroup?: boolean;
}

export interface PoolConfig {
  port: number;
  apiKey: string | null;
  remoteClient: boolean;
  configPath: string;
}

export interface QuotaBucket {
  utilization?: number | null;
  reset?: number | null;
}

export interface QuotaGroup {
  fiveHour?: QuotaBucket | null;
  weekly?: QuotaBucket | null;
  blockedUntil?: number | null;
}

export interface AccountQuota {
  unified5h?: number | null;
  unified7d?: number | null;
  unified5hReset?: number | null;
  unified7dReset?: number | null;
  unified7dFable?: number | null;
  unified7dFableReset?: number | null;
  unified7dSonnet?: number | null;
  unified7dSonnetReset?: number | null;
  sessionWindowStated?: boolean | null;
  agyGroups?: {
    gemini?: QuotaGroup;
    "3p"?: QuotaGroup;
  };
  modelWeekly?: Record<string, { utilization?: number | null; reset?: number | null; at?: number | null }>;
  grokRateLimit?: {
    requestsUsed?: number | null;
    tokensUsed?: number | null;
  };
  cursorUsage?: {
    usedPercent?: number | null;
  };
}

export interface AccountStatus {
  name: string;
  accountUuid?: string | null;
  status?: string | null;
  errorReason?: string | null;
  planType?: string | null;
  usable?: boolean;
  enabled?: boolean;
  priority?: number | null;
  order?: number | null;
  rateLimitedUntil?: number | null;
  capacityCooling?: Record<string, number | string> | null;
  capacityRecovered?: Record<string, number | string> | null;
  inflight?: number;
  maxConcurrent?: number;
  quota?: AccountQuota | null;
}

export interface ModelRoute {
  model?: string;
  reason?: string;
  account?: string;
  n?: number;
}

export interface ProxyStatus {
  currentAccount?: string | null;
  currentAccountUuid?: string | null;
  manualAccount?: { name: string; n?: number } | null;
  switchThreshold?: number;
  usableCount?: number;
  totalCount?: number;
  modelRoutes?: ModelRoute[];
  accounts: AccountStatus[];
}

export interface OrderedAccount {
  account: AccountStatus;
  configIndex: number; // 1-based index matching /teamproxy/accounts/<n>/...
}

export interface ActiveTabContext {
  spaceId: string;
  tabId: string;
  machine: string | null;
  pool: PoolId | null;
  leadTerminal: string | null;
  leadPane: string | null;
  isCoordinator: boolean;
  legacyFooterPane: string | null;
}

export interface WorkerEntry {
  address: string;
  name: string;
  parent: string | null;
  depth: number;
  status: "working" | "blocked" | "done" | "idle" | "error" | "running";
  programName: string;
  programIcon: string | null;
  programTint: boolean;
  isAgent: boolean;
  cwdShort: string;
  paneId: string | null;
  inActiveTab: boolean;
  remoteMachine: string | null;
  previewLines: string[];
  report: string | null;
}
