import { createContext } from "react";
import type { ChatVisualizationResolver } from "../../stores/files/chatVisualizationLoader";

/** Resolves links and HTML against the conversation's source. */
export interface ChatVisualizationContextValue {
  enabled: boolean;
  resolve: ChatVisualizationResolver;
}

export const ChatVisualizationContext = createContext<ChatVisualizationContextValue | null>(null);
