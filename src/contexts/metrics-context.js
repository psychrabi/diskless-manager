import { createContext } from "react";

export const MetricsContext = createContext(null);
/// Connection state and error, split out so 1 Hz metric updates do not
/// re-render consumers that only need the stream status.
export const MetricsStatusContext = createContext(null);
