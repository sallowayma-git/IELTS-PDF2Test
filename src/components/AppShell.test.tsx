// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const go=vi.hoisted(()=>vi.fn());
vi.mock("../app/router",()=>({go}));
import { AppShell } from "./AppShell";
beforeEach(()=>{window.localStorage.clear();vi.clearAllMocks();});
afterEach(cleanup);
it("the logo toggles the sidebar without navigating and keeps navigation and badges accessible",()=>{
 const view=render(<AppShell route={{name:"data"}} importBadge={3}><p>Data content</p></AppShell>);
 fireEvent.click(screen.getByRole("button",{name:"折叠侧边栏"}));
 expect(go).not.toHaveBeenCalled();
 expect(screen.getByRole("button",{name:"展开侧边栏"}).getAttribute("aria-expanded")).toBe("false");
 expect(screen.getByTestId("nav-import-badge").textContent).toBe("3");
 fireEvent.click(screen.getByRole("button",{name:"题库"}));expect(go).toHaveBeenCalledWith("/library");
 view.rerender(<AppShell route={{name:"library"}} importBadge={3}><p>Catalog content</p></AppShell>);
 expect(screen.getByRole("button",{name:"展开侧边栏"})).toBeTruthy();
 fireEvent.click(screen.getByRole("button",{name:"展开侧边栏"}));
 expect(screen.getByRole("button",{name:"折叠侧边栏"}).getAttribute("aria-expanded")).toBe("true");
 expect(screen.getByText("Catalog content")).toBeTruthy();
});
it("remembers the chosen width after remount and keeps immersive editors free of the sidebar",()=>{
 const view=render(<AppShell route={{name:"data"}}><p>Data</p></AppShell>);
 fireEvent.click(screen.getByRole("button",{name:"折叠侧边栏"}));view.unmount();
 const reopened=render(<AppShell route={{name:"settings"}}><p>Settings</p></AppShell>);
 expect(screen.getByRole("button",{name:"展开侧边栏"})).toBeTruthy();
 reopened.rerender(<AppShell route={{name:"writing-workspace",itemId:"w1"}}><p>Editor</p></AppShell>);
 expect(screen.queryByRole("navigation",{name:"主导航"})).toBeNull();expect(screen.getByText("Editor")).toBeTruthy();
});
