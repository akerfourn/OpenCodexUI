import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key })
}));

import { TurnErrorRow } from "../src/components/messages/TurnErrorRow";

describe("TurnErrorRow", () => {
  it("should expose the turn diagnostic action in developer mode", () => {
    const markup = renderToStaticMarkup(
      <TurnErrorRow
        turnId="turn-1"
        message="The turn failed."
        showTurnDiagnostic
        onOpenTurnDiagnostic={vi.fn()}
      />
    );

    expect(markup).toContain('data-testid="BugReportOutlinedIcon"');
    expect(markup).toContain('aria-label="turnDiagnostics.title"');
  });

  it("should display the final error details outside developer mode", () => {
    const markup = renderToStaticMarkup(
      <TurnErrorRow turnId="turn-1" message="The engine disconnected." />
    );

    expect(markup).toContain("message.turnFailed");
    expect(markup).toContain("The engine disconnected.");
    expect(markup).not.toContain('data-testid="BugReportOutlinedIcon"');
  });

  it("should show each distinct journal error and prefer the full final message", () => {
    const finalMessage = `The attempt failed.\n${"Extra detail. ".repeat(25).trim()}`;
    const summary = `${finalMessage.replace("\n", " ").slice(0, 237)}...`;
    const readMessages = vi.fn().mockReturnValue([
      "The connection timed out.",
      "The connection  timed out.",
      summary,
      "The server is unavailable."
    ]);
    const markup = renderToStaticMarkup(
      <TurnErrorRow
        turnId="turn-1"
        message={finalMessage}
        errorLog={{ watch: () => vi.fn(), readMessages }}
      />
    );

    expect(readMessages).toHaveBeenCalledWith("turn-1");
    expect(markup.match(/<li\b/g)).toHaveLength(3);
    expect(markup).toContain("The server is unavailable.");
    expect(markup).toContain(finalMessage);
    expect(markup).not.toContain(summary);
  });
});
