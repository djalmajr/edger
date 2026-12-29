import { Button } from "@edger/ui/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@edger/ui/components/ui/card";
import {
  InputGroup,
  InputGroupButton,
  InputGroupInput,
} from "@edger/ui/components/ui/input-group";
import { Input } from "@edger/ui/components/ui/input";
import { Label } from "@edger/ui/components/ui/label";
import { Separator } from "@edger/ui/components/ui/separator";
import * as React from "react";

import {
  adminSession,
  type AdminSession,
  ApiError,
  isCredentialRefused,
  loadAll,
  loginAs,
  loginOptions,
  type LoginOptions,
} from "../lib/api";
import { type TranslationKey, useI18n } from "../lib/i18n";
import {
  EyeGlyph,
  EyeOffGlyph,
  LogInGlyph,
  UsersGlyph,
} from "./glyphs";
import { LanguageMenu, ThemeMenu } from "./preference-menus";

export function AdminLogin({
  onAuthenticated,
  refused = false,
}: {
  onAuthenticated(token: string): void;
  /** The server refused the credential that the console had. */
  refused?: boolean;
}) {
  const { t } = useI18n();
  const [options, setOptions] = React.useState<LoginOptions | null>();
  const [username, setUsername] = React.useState("");
  const [password, setPassword] = React.useState("");
  const [showPassword, setShowPassword] = React.useState(false);
  const [token, setToken] = React.useState("");
  const [showToken, setShowToken] = React.useState(false);
  const [tokenOpen, setTokenOpen] = React.useState(false);
  const [submittingForm, setSubmittingForm] = React.useState<
    "password" | "token" | null
  >(null);
  // `error` is only the refused-credential notice at the top. Form errors
  // live next to the field that was submitted.
  const [error, setError] = React.useState(refused ? t("auth.refused") : "");
  const [passwordError, setPasswordError] = React.useState("");
  const [tokenError, setTokenError] = React.useState("");
  const usernameInputRef = React.useRef<HTMLInputElement>(null);
  const usernameFocusAttempted = React.useRef(false);

  const optionsPending = options === undefined;
  // Pending shows no password form or state-dependent copy. Once answered,
  // an unknown answer keeps the form unless passwords are explicitly off.
  const passwordEnabled = !optionsPending && options?.passwordEnabled !== false;
  // The seed claim is only shown when the runtime confirms it.
  const rootSeeded =
    options?.passwordEnabled === true && options?.rootSeeded === true;
  // Copy states: a confirmed seed, an explicit "passwords off", or the
  // neutral token sentence. The neutral sentence also covers an unknown or
  // malformed /login-options answer — the screen never asserts a fact the
  // runtime did not confirm, and never promises actions the token cannot do.
  const copyKey: TranslationKey = rootSeeded
    ? "auth.rootSeeded"
    : options?.passwordEnabled === false
      ? "auth.passwordUnavailable"
      : "auth.alsoWithToken";

  // The seed claim is only shown when the runtime confirms it; an unknown or
  // partial /login-options answer must never present a fact it did not give.
  React.useEffect(() => {
    let cancelled = false;
    void loginOptions().then((data) => {
      if (!cancelled) setOptions(data);
    });
    return () => {
      cancelled = true;
    };
  }, []);

  React.useEffect(() => {
    if (!passwordEnabled || usernameFocusAttempted.current) return;
    // Only attempt focus when the delayed form first mounts, never when the
    // token form is later closed or another control already has focus.
    usernameFocusAttempted.current = true;
    const input = usernameInputRef.current;
    if (!input || tokenOpen) return;
    const active = input.ownerDocument.activeElement;
    if (
      !active ||
      active.matches("input, textarea, select, button") ||
      (active !== input.ownerDocument.body &&
        !input.closest("[data-slot='card']")?.contains(active))
    ) {
      return;
    }
    input.focus();
  }, [passwordEnabled, tokenOpen]);

  /**
   * Whether the server accepted the credential and only the data did not come.
   * The console then opens with that error and tries again; staying here would
   * throw a good session away.
   */
  async function loads(token: string, identity?: AdminSession) {
    try {
      await loadAll(token, identity);
    } catch (reason) {
      if (isCredentialRefused(reason)) throw reason;
    }
  }

  function describeLoginError(reason: unknown): string {
    if (reason instanceof ApiError) {
      if (reason.status === 401) return t("auth.invalidCredentials");
      if (reason.status === 429) return t("auth.rateLimited");
      if (reason.status === 503) return t("auth.unavailable");
      return t("auth.loginFailed");
    }
    return t("auth.networkError");
  }

  async function submitPassword(
    event: React.FormEvent<HTMLFormElement>,
  ): Promise<void> {
    event.preventDefault();
    if (submittingForm !== null) return;
    const name = username.trim();
    if (!name || !password) return;
    setSubmittingForm("password");
    setError("");
    setPasswordError("");
    try {
      const result = await loginAs(name, password);
      // A pending password is a valid session: the root app shows the change
      // screen from /api/admin/session. Only a non-pending token validates
      // the data routes here — a token that cannot load the runtime is not a
      // session.
      if (!result.mustChangePassword) await loads(result.token);
      onAuthenticated(result.token);
    } catch (reason) {
      // Fixed copy per status: the password never reaches the error surface.
      setPasswordError(describeLoginError(reason));
    } finally {
      setSubmittingForm(null);
    }
  }

  // The legacy root/egk_/OIDC path: the token itself is the credential,
  // validated with loadAll exactly like before.
  async function submitToken(
    event: React.FormEvent<HTMLFormElement>,
  ): Promise<void> {
    event.preventDefault();
    if (submittingForm !== null) return;
    const value = token.trim();
    if (!value) return;
    setSubmittingForm("token");
    setError("");
    setTokenError("");
    try {
      const identity = await adminSession(value);
      // A pending token is a valid session: the root app shows the change
      // screen. Only a non-pending credential validates the data routes
      // here, exactly like before.
      if (!identity.mustChangePassword) await loads(value, identity);
      onAuthenticated(value);
    } catch (reason) {
      setTokenError(
        reason instanceof ApiError && reason.status === 401
          ? t("auth.tokenInvalid")
          : reason instanceof Error
            ? reason.message
            : t("auth.loginFailed"),
      );
    } finally {
      setSubmittingForm(null);
    }
  }

  return (
    <main className="grid min-h-screen place-items-center bg-sidebar p-4">
      <Card className="w-full max-w-md rounded-md border border-border shadow-sm ring-0">
        <CardHeader>
          <div className="flex min-w-0 items-center gap-3">
            <span className="grid size-10 shrink-0 place-items-center rounded-lg bg-primary/15 text-primary">
              <UsersGlyph className="size-5" />
            </span>
            <div className="min-w-0">
              <CardTitle>{t("auth.title")}</CardTitle>
              <CardDescription>{t("auth.description")}</CardDescription>
              <p
                aria-busy={optionsPending}
                className="text-sm text-muted-foreground"
              >
                {optionsPending ? <br /> : t(copyKey)}
              </p>
            </div>
          </div>
          <CardAction>
            <div className="flex shrink-0 items-center gap-1">
              <LanguageMenu />
              <ThemeMenu />
            </div>
          </CardAction>
        </CardHeader>
        <CardContent>
          <div className="grid gap-4">
            {passwordEnabled && (
              <form className="grid gap-4" onSubmit={submitPassword}>
                <div className="grid gap-2">
                  <Label htmlFor="login-username">
                    {t("auth.username")}
                  </Label>
                  <Input
                    autoCapitalize="off"
                    autoComplete="username"
                    autoCorrect="off"
                    id="login-username"
                    ref={usernameInputRef}
                    spellCheck={false}
                    value={username}
                    onChange={(event) => {
                      setUsername(event.target.value);
                      setPasswordError("");
                    }}
                  />
                </div>
                <div className="grid gap-2">
                  <Label htmlFor="login-password">
                    {t("auth.password")}
                  </Label>
                  <InputGroup>
                    <InputGroupInput
                      aria-describedby={passwordError ? "login-password-error" : undefined}
                      aria-invalid={passwordError ? true : undefined}
                      autoComplete="current-password"
                      id="login-password"
                      type={showPassword ? "text" : "password"}
                      value={password}
                      onChange={(event) => {
                        setPassword(event.target.value);
                        setPasswordError("");
                      }}
                    />
                    <InputGroupButton
                      aria-label={
                        showPassword
                          ? t("auth.hidePassword")
                          : t("auth.showPassword")
                      }
                      size="icon-sm"
                      type="button"
                      onClick={() => setShowPassword((value) => !value)}
                    >
                      {showPassword ? <EyeOffGlyph /> : <EyeGlyph />}
                    </InputGroupButton>
                  </InputGroup>
                  {passwordError && (
                    <p className="text-sm text-destructive" id="login-password-error" role="alert">
                      {passwordError}
                    </p>
                  )}
                </div>
                <Button
                  disabled={
                    submittingForm !== null || !username.trim() || !password
                  }
                  type="submit"
                >
                  <LogInGlyph />
                  {submittingForm === "password"
                    ? t("auth.entering")
                    : t("auth.enter")}
                </Button>
              </form>
            )}
            {error && (
              <p role="alert" className="rounded-lg border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-red-700 dark:text-destructive">
                {error}
              </p>
            )}
            <Separator />
            <button
              className="justify-self-start text-xs text-muted-foreground underline-offset-2 hover:underline"
              type="button"
              onClick={() => {
                setTokenOpen((value) => !value);
                setPasswordError("");
                setTokenError("");
              }}
            >
              {t("auth.enterWithToken")}
            </button>
            {tokenOpen && (
              <form className="grid gap-2" onSubmit={submitToken}>
                <Label htmlFor="login-token">{t("auth.token")}</Label>
                <InputGroup>
                  <InputGroupInput
                    aria-describedby={tokenError ? "login-token-error" : undefined}
                    aria-invalid={tokenError ? true : undefined}
                    autoComplete="off"
                    id="login-token"
                    type={showToken ? "text" : "password"}
                    value={token}
                    onChange={(event) => {
                      setToken(event.target.value);
                      setTokenError("");
                    }}
                  />
                  <InputGroupButton
                    aria-label={
                      showToken ? t("auth.hideToken") : t("auth.showToken")
                    }
                    size="icon-sm"
                    type="button"
                    onClick={() => setShowToken((value) => !value)}
                  >
                    {showToken ? <EyeOffGlyph /> : <EyeGlyph />}
                  </InputGroupButton>
                </InputGroup>
                {tokenError && (
                  <p className="text-sm text-destructive" id="login-token-error" role="alert">
                    {tokenError}
                  </p>
                )}
                <Button
                  disabled={submittingForm !== null || !token.trim()}
                  type="submit"
                  variant="outline"
                >
                  {submittingForm === "token"
                    ? t("auth.entering")
                    : t("auth.enter")}
                </Button>
              </form>
            )}
          </div>
        </CardContent>
      </Card>
    </main>
  );
}
