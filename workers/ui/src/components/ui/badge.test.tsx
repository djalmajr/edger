import { describe, expect, it } from "vitest";
import { GlobalRegistrator } from "@happy-dom/global-registrator";

// The repository pattern: happy-dom is registered by the test itself (no
// vitest environment) at module scope, before testing-library is imported
// — `screen` binds to the document on import.
if (!("happyDOM" in globalThis)) {
  GlobalRegistrator.register({ url: "http://localhost/ui/" });
}

const { render, screen } = await import("@testing-library/react");
const { Badge } = await import("./badge");

describe("Badge", () => {
  // Mutation captured: collapsing the variant→class map (e.g. always using the
  // default style) would put bg-primary on a destructive badge → fails.
  it("maps each variant to its style class", () => {
    render(
      <>
        <Badge>def</Badge>
        <Badge variant="secondary">sec</Badge>
        <Badge variant="destructive">des</Badge>
      </>,
    );
    expect(screen.getByText("def").className).toContain("bg-primary");
    expect(screen.getByText("sec").className).toContain("bg-secondary");
    expect(screen.getByText("des").className).toContain("bg-destructive");
  });
});
