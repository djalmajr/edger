import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import * as React from "react";

import { useI18n } from "../lib/i18n";
import { LoadError } from "./live-state";
import { LanguageMenu, ThemeMenu } from "./preference-menus";

/**
 * The console with a session and without its first data. The server did not
 * refuse the credential, so it stays; the way out is to log out.
 */
export function FirstLoadError({
  message,
  onLogout,
  onRetry,
}: {
  message: string;
  onLogout(): void;
  onRetry(): Promise<unknown>;
}) {
  const { t } = useI18n();
  const [retrying, setRetrying] = React.useState(false);
  async function retry() {
    setRetrying(true);
    await onRetry();
    setRetrying(false);
  }
  return (
    <main className="grid min-h-screen place-items-center bg-sidebar p-4">
      <Card className="w-full max-w-md rounded-md border border-border shadow-sm ring-0">
        <CardHeader>
          <CardTitle>{t("firstLoad.title")}</CardTitle>
          <CardDescription>{t("firstLoad.description")}</CardDescription>
          <CardAction>
            <div className="flex shrink-0 items-center gap-1">
              <LanguageMenu />
              <ThemeMenu />
            </div>
          </CardAction>
        </CardHeader>
        <CardContent className="grid gap-4">
          <LoadError messages={[message]} />
          <div className="flex flex-wrap items-center gap-2">
            <Button onClick={() => void retry()}>{t("live.retry")}</Button>
            <Button onClick={onLogout} variant="outline">
              {t("account.logout")}
            </Button>
            <p className="text-sm text-muted-foreground" role="status">
              {retrying && t("live.retrying")}
            </p>
          </div>
        </CardContent>
      </Card>
    </main>
  );
}
