import { defineWebViewRpc } from "@muqun/desktop/webview";

export type SimfarmTargetOs = "macos" | "linux" | "windows";
export type SimfarmTransportTier =
  | "local"
  | "gateway_e2ee"
  | "ssh"
  | "peer_exec_lan"
  | "direct";

export interface PairedComputerInfo {
  readonly id: string;
  readonly serverId?: string;
  readonly name: string;
  readonly isLocal: boolean;
  readonly online: boolean;
  readonly reachable: boolean;
  readonly os?: SimfarmTargetOs | string | null;
  readonly host?: string | null;
  readonly capabilities?: readonly string[];
  readonly privateNetwork?: boolean;
  readonly source?: string;
}

export type SimfarmConnectionMode = "gateway" | "ssh" | "direct";
export type SimfarmAndroidMaxSize = "640" | "1024" | "1440" | "1920";

export interface SimfarmSettings {
  readonly machine: string;
  readonly port: number;
  readonly providers: string;
  readonly includeMock: boolean;
  readonly autoStart: boolean;
  readonly syncAppearance: boolean;
  readonly androidMaxSize: SimfarmAndroidMaxSize;
  readonly commandPath: string;
  readonly connectionMode: SimfarmConnectionMode;
  readonly sshHost: string;
  readonly directUrl: string;
}

export interface SimfarmHealthSummary {
  readonly ok: boolean;
  readonly uptime: number;
  readonly devices: number;
  readonly booted: number;
  readonly sessions: number;
}

export interface SimfarmHostState {
  readonly settings: SimfarmSettings;
  readonly computers: readonly PairedComputerInfo[];
  readonly selectedComputer: PairedComputerInfo;
  readonly running: boolean;
  readonly os?: SimfarmTargetOs | string | null;
  readonly supportedProviders?: readonly string[];
  readonly health?: SimfarmHealthSummary | null;
  readonly transportTier?: SimfarmTransportTier;
  readonly bindHost?: string;
  readonly canStart?: boolean;
  readonly upgradeRequired?: boolean;
  readonly message?: string;
  readonly stdoutTail?: string;
  readonly startCommandPreview: string;
  readonly localViewerUrl: string;
}

export type SimfarmPanelRpc = {
  getState: {
    params: undefined;
    result: SimfarmHostState;
  };
  selectComputer: {
    params: { readonly machine: string; readonly autoStart?: boolean };
    result: SimfarmHostState;
  };
  startDaemon: {
    params: {
      readonly providers?: string;
      readonly includeMock?: boolean;
    } | undefined;
    result: SimfarmHostState;
  };
  stopDaemon: {
    params: undefined;
    result: SimfarmHostState;
  };
  restartDaemon: {
    params: undefined;
    result: SimfarmHostState;
  };
  updateSettings: {
    params: Partial<SimfarmSettings>;
    result: SimfarmHostState;
  };
  openExternalBrowser: {
    params: undefined;
    result: { readonly opened: boolean; readonly url: string };
  };
};

export const simfarmPanelRpc = defineWebViewRpc<SimfarmPanelRpc>("/__muqun_rpc");
