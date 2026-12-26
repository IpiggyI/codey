import { useEffect, useId, useState, type KeyboardEvent, type ReactNode } from "react";
import {
  IconBook2,
  IconCpu,
  IconDatabaseExport,
  IconLayoutDashboard,
  IconServer,
  IconSparkles,
  IconUsersGroup,
} from "@tabler/icons-react";
import { SettingsPageHeaderTarget } from "./SettingsPageHeader";

// 新增页面时追加条目并在 App 的 sections 中提供对应内容；分组按首次出现的顺序展示。
const SETTINGS_PAGES = [
  { id: "overview", title: "基础功能", icon: IconLayoutDashboard, group: "核心配置" },
  { id: "models", title: "provider 与模型", icon: IconCpu, group: "核心配置" },
  { id: "prompt", title: "提示词优化", icon: IconSparkles, group: "核心配置" },
  { id: "subagents", title: "子代理优化", icon: IconUsersGroup, group: "核心配置" },
  { id: "mcp", title: "MCP 管理", icon: IconServer, group: "扩展生态" },
  { id: "skills", title: "Skill 管理", icon: IconBook2, group: "扩展生态" },
  { id: "storageCleanup", title: "存储清理", icon: IconDatabaseExport, group: "系统维护" },
] as const;

const SETTINGS_GROUPS = [...new Set(SETTINGS_PAGES.map((page) => page.group))];
const SETTINGS_GROUP_ENTRIES = SETTINGS_GROUPS.map(
  (group) => [group, SETTINGS_PAGES.filter((page) => page.group === group)] as const,
);
const MENU_PAGES = SETTINGS_GROUP_ENTRIES.flatMap(([, pages]) => pages);
const MENU_NAVIGATION_KEYS = new Set([
  "ArrowDown",
  "ArrowUp",
  "ArrowRight",
  "ArrowLeft",
  "Home",
  "End",
]);

export type SettingsPageId = (typeof SETTINGS_PAGES)[number]["id"];
type SettingsSection = ReactNode | ((active: boolean) => ReactNode);

type SettingsLayoutProps = {
  active?: boolean;
  brand?: ReactNode;
  hidden?: boolean;
  sections: Record<SettingsPageId, SettingsSection>;
  sidebarFooter?: ReactNode;
  contentHeader?: ReactNode;
  /** 浮在内容区底部的操作条，例如未保存更改提示。 */
  contentFooter?: ReactNode;
  /** 外部请求切换到指定页面；每次请求递增 seq，同一页面也能重复触发。 */
  navigationRequest?: { page: SettingsPageId; seq: number } | null;
};

function SettingsPageContent({ children, labelledBy }: {
  children: ReactNode;
  labelledBy: string;
}) {
  const [headerTarget, setHeaderTarget] = useState<HTMLDivElement | null>(null);

  return (
    <SettingsPageHeaderTarget.Provider value={headerTarget}>
      <div className="settings-page-header-host" ref={setHeaderTarget} />
      <div
        className="settings-page-scroll page-scroll"
        aria-labelledby={labelledBy}
        tabIndex={0}
      >
        <div className="page">{children}</div>
      </div>
    </SettingsPageHeaderTarget.Provider>
  );
}

export function SettingsLayout({ active: layoutActive = true, brand, sections, sidebarFooter, contentHeader, contentFooter, hidden = false, navigationRequest }: SettingsLayoutProps) {
  const [activePage, setActivePage] = useState<SettingsPageId>("overview");
  const [visitedPages, setVisitedPages] = useState<ReadonlySet<SettingsPageId>>(
    () => new Set(["overview"]),
  );
  const id = useId();

  function selectPage(page: SettingsPageId) {
    setVisitedPages((visited) => visited.has(page) ? visited : new Set([...visited, page]));
    setActivePage(page);
  }

  useEffect(() => {
    if (!navigationRequest) return;
    selectPage(navigationRequest.page);
  }, [navigationRequest]);

  function handleMenuKeyDown(event: KeyboardEvent<HTMLDivElement>) {
    if (!MENU_NAVIGATION_KEYS.has(event.key)) return;
    const items = Array.from(
      event.currentTarget.querySelectorAll<HTMLButtonElement>("button.settings-nav-item"),
    );
    const currentIndex = items.indexOf(event.target as HTMLButtonElement);
    if (currentIndex === -1 || items.length === 0) return;
    event.preventDefault();
    let nextIndex = currentIndex;
    if (event.key === "Home") {
      nextIndex = 0;
    } else if (event.key === "End") {
      nextIndex = items.length - 1;
    } else {
      const step = event.key === "ArrowDown" || event.key === "ArrowRight" ? 1 : -1;
      nextIndex = (currentIndex + step + items.length) % items.length;
    }
    const nextButton = items[nextIndex];
    const nextPage = MENU_PAGES[nextIndex];
    if (nextButton && nextPage) {
      selectPage(nextPage.id);
      nextButton.focus();
    }
  }

  return (
    <div className="settings-layout" hidden={hidden}>
      <nav className="settings-sidebar" aria-label="配置功能菜单">
        {brand && <div className="settings-sidebar-header">{brand}</div>}
        <div className="settings-sidebar-menu" onKeyDown={handleMenuKeyDown}>
          {SETTINGS_GROUP_ENTRIES.map(([group, pages]) => (
            <div key={group} className="settings-nav-group">
              <div className="settings-nav-group-title">{group}</div>
              {pages.map((page) => {
                const Icon = page.icon;
                return (
                  <button
                    key={page.id}
                    id={`${id}-menu-${page.id}`}
                    type="button"
                    className="settings-nav-item"
                    aria-current={activePage === page.id ? "page" : undefined}
                    aria-controls={`${id}-page-${page.id}`}
                    onClick={() => selectPage(page.id)}
                  >
                    <span className="settings-nav-icon" aria-hidden="true">
                      <Icon size={15} stroke={2} />
                    </span>
                    <span>{page.title}</span>
                  </button>
                );
              })}
            </div>
          ))}
        </div>
        {sidebarFooter && <div className="settings-sidebar-footer">{sidebarFooter}</div>}
      </nav>

      <div className="settings-content" id="codey-settings-content" tabIndex={-1}>
        {contentHeader}
        {/* 首次访问时挂载页面，之后隐藏而不卸载，保留草稿、展开状态和异步加载结果。 */}
        {SETTINGS_PAGES.map((page) => {
          const active = layoutActive && !hidden && activePage === page.id;
          const content = sections[page.id];
          return (
            <section
              key={page.id}
              id={`${id}-page-${page.id}`}
              className="settings-page"
              aria-labelledby={`${id}-menu-${page.id}`}
              hidden={!active}
            >
              {visitedPages.has(page.id) && (
                <SettingsPageContent labelledBy={`${id}-menu-${page.id}`}>
                  {typeof content === "function" ? content(active) : content}
                </SettingsPageContent>
              )}
            </section>
          );
        })}
        {contentFooter}
      </div>
    </div>
  );
}
