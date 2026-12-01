import { describe, expect, it } from "vitest";
import { escapeHtml, highlightKeyword } from "../src/utils/text-highlight";

describe("text-highlight XSS escaping", () => {
  it("escapes raw HTML payloads when searchKeyword is empty", () => {
    const payload = '<img src=x onerror="alert(1)">';
    const out = highlightKeyword(payload, "");
    expect(out).toBe("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;");
    expect(out).not.toContain("<img");
  });

  it("escapes surrounding HTML tags when keyword matches", () => {
    const payload = "<script>alert(1)</script>";
    const out = highlightKeyword(payload, "alert");
    expect(out).toBe('&lt;script&gt;<mark class="kw-hit">alert</mark>(1)&lt;/script&gt;');
    expect(out).not.toContain("<script>");
  });

  it("escapes &, <, >, \", ' in escapeHtml", () => {
    expect(escapeHtml(`a&b<c>d"e'f`)).toBe("a&amp;b&lt;c&gt;d&quot;e&#39;f");
  });
});
