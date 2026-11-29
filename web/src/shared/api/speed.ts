import type { components } from "@/generated/openapi-types";
import { request } from "./base";

type Schemas = components["schemas"];

export type SpeedResponse = Schemas["SpeedResponse"];
export type SpeedSloResult = Schemas["SpeedSloResult"];
export type SpeedHop = Schemas["SpeedHop"];
export type SpeedRoute = Schemas["SpeedRoute"];
export type SpeedRouteGroup = Schemas["SpeedRouteGroup"];
export type SpeedCatalogRpc = Schemas["SpeedCatalogRpc"];
export type SpeedEventLoop = Schemas["SpeedEventLoop"];
export type SpeedExemplar = Schemas["SpeedExemplar"];
export type SpeedWebVital = Schemas["SpeedWebVital"];
export type SpeedCatalogWriter = Schemas["SpeedCatalogWriter"];
export type SpeedWindow = SpeedResponse["window"];

export const SPEED_WINDOWS: readonly SpeedWindow[] = ["1h", "24h", "7d"];

export function fetchSpeed(window: SpeedWindow): Promise<SpeedResponse> {
  return request<SpeedResponse>(`/speed?window=${encodeURIComponent(window)}`, { method: "GET" });
}
