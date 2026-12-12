import { useContext } from "react";
import { MetricsContext, MetricsStatusContext } from "./metrics-context";

export const useMetrics = () => {
  const context = useContext(MetricsContext);
  if (!context) {
    throw new Error("useMetrics must be used within MetricsProvider");
  }
  return context;
};

export const useMetricsStatus = () => {
  const context = useContext(MetricsStatusContext);
  if (!context) {
    throw new Error("useMetricsStatus must be used within MetricsProvider");
  }
  return context;
};
