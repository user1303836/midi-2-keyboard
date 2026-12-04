import { AlertTriangle, Check, Loader2, ShieldCheck } from "lucide-react";
import { useEffect, useState, type ReactNode } from "react";

import type { WindowsKeyMode } from "@/bindings/WindowsKeyMode";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/misc";
import { ConfirmDialog } from "@/components/ui/overlays";
import type { DriverStatus } from "@/bindings/DriverStatus";
import { installDriver, refreshDriver, removeDriver, useApp } from "@/lib/store";
import { cn } from "@/lib/utils";

// Settings → Output → "How keys are sent" (Windows): the three ways through SendInput, and the
// driver, which is a device of its own and so has a state, an install and a removal.

/** The driver is installed and answering: keys can go through it. */
export function driverReady(status: DriverStatus | null): boolean {
  return status?.driver.state === "ready";
}

export function KeyModeSetting() {
  const mode = useApp((state) => state.config.settings.injector.windows_key_mode);
  const updateSettings = useApp((state) => state.updateSettings);
  const setMode = (value: WindowsKeyMode) =>
    updateSettings((s) => ({ ...s, injector: { ...s.injector, windows_key_mode: value } }));

  useEffect(() => {
    void refreshDriver();
  }, []);

  return (
    <div>
      <div className="text-fg">How keys are sent</div>
      <div className="mt-0.5 text-sm leading-snug text-fg-faint">
        Automatic suits nearly everything. Change it when a particular game or program does not react.
      </div>
      <div role="radiogroup" aria-label="How keys are sent" className="mt-2 flex flex-col">
        <ModeRow mode={mode} value="auto" title="Automatic" onSelect={setMode}>
          Works for normal applications and most games.
        </ModeRow>
        <ModeRow mode={mode} value="scan_code" title="Scan codes" onSelect={setMode}>
          For games that read the keyboard directly. Numpad keys act as navigation keys this way.
        </ModeRow>
        <ModeRow mode={mode} value="virtual_key" title="Virtual keys" onSelect={setMode}>
          For the rare program that mishandles scan codes.
        </ModeRow>
        <DriverCard mode={mode} onSelect={setMode} />
      </div>
    </div>
  );
}

function ModeRow({
  mode,
  value,
  title,
  disabled,
  onSelect,
  children,
}: {
  mode: WindowsKeyMode;
  value: WindowsKeyMode;
  title: ReactNode;
  disabled?: boolean;
  onSelect: (value: WindowsKeyMode) => void;
  children?: ReactNode;
}) {
  return (
    <label
      className={cn(
        "flex items-start gap-2.5 rounded-md px-2 py-1.5",
        disabled ? "cursor-default" : "cursor-pointer hover:bg-hover",
      )}
    >
      <input
        type="radio"
        name="windows-key-mode"
        value={value}
        checked={mode === value}
        disabled={disabled}
        onChange={() => onSelect(value)}
        className="mt-[3px] size-[14px] shrink-0 accent-accent disabled:opacity-50"
      />
      <span className="min-w-0 flex-1">
        <span className={cn("text-fg", disabled && mode !== value && "text-fg-muted")}>{title}</span>
        {children && <span className="mt-0.5 block text-sm leading-snug text-fg-faint">{children}</span>}
      </span>
    </label>
  );
}

/** The engine's backend name while keys go through the driver (`Injector::name`). */
export const DRIVER_BACKEND = "windows-driver";

function DriverCard({ mode, onSelect }: { mode: WindowsKeyMode; onSelect: (value: WindowsKeyMode) => void }) {
  const status = useApp((state) => state.driver);
  const busy = useApp((state) => state.driverBusy);
  const note = useApp((state) => state.driverNote);
  const backend = useApp((state) => state.engine.backend);
  const notice = useApp((state) => state.backendNotice);
  const [confirmRemove, setConfirmRemove] = useState(false);

  // The engine switches between the driver and SendInput on its own (the driver is installed,
  // removed, updated): look again when it does.
  useEffect(() => {
    void refreshDriver();
  }, [backend]);

  const ready = driverReady(status);
  const chosen = mode === "driver";
  const driver = status?.driver;
  const state = driver?.state;
  const packaged = status?.packaged ?? true;
  // Windows still has to restart to finish an install, an update or a removal.
  const restart = status?.restart_needed === true;
  const update = ready && status?.update_available === true;
  // Something of it is on this machine, so there is something to remove.
  const installed =
    ready || state === "incompatible" || state === "failed" || restart || (status?.installed_version ?? "") !== "";

  // Where it stands, in a badge next to the title.
  const badge =
    status === null ? (
      <Badge>checking…</Badge>
    ) : restart ? (
      <Badge tone="warn">restart Windows to finish</Badge>
    ) : update ? (
      <Badge tone="accent" title={`Version ${status.installed_version} is installed`}>
        update available
      </Badge>
    ) : driver?.state === "ready" ? (
      <Badge tone="midi" title={status.installed_version ? `Version ${status.installed_version}` : undefined}>
        installed
      </Badge>
    ) : state === "incompatible" ? (
      <Badge tone="warn">needs an update</Badge>
    ) : state === "failed" ? (
      <Badge tone="warn">not answering</Badge>
    ) : !packaged ? (
      <Badge>not in this build</Badge>
    ) : state === "not_installed" ? (
      <Badge>not installed</Badge>
    ) : (
      <Badge>not available</Badge>
    );

  // The mode is chosen but the engine sends the Automatic way: why, and until when.
  const fallback =
    chosen && status !== null && backend !== "" && backend !== DRIVER_BACKEND
      ? ready
        ? notice || "Keys switch over to the driver within a few seconds."
        : restart
          ? "Keys are sent the Automatic way until Windows has restarted."
          : state === "incompatible"
            ? "The installed driver belongs to another version of this app, so keys are sent the Automatic way until it is replaced."
            : state === "failed"
              ? "The driver does not answer, so keys are sent the Automatic way."
              : !packaged
                ? "This build does not include the driver, so keys are sent the Automatic way."
                : state === "not_installed"
                  ? "The driver is not installed, so keys are sent the Automatic way until it is."
                  : "The driver is not available here, so keys are sent the Automatic way."
      : null;

  // The one thing to do about it, if any (only with the package of this build at hand).
  const install =
    !packaged || status === null || restart
      ? null
      : update
        ? { label: "Update driver", busyLabel: "Updating…", force: false }
        : ready
          ? null
          : state === "not_installed"
            ? { label: "Install driver", busyLabel: "Installing…", force: false }
            : state === "incompatible"
              ? { label: "Replace driver", busyLabel: "Replacing…", force: true }
              : state === "failed"
                ? { label: "Install again", busyLabel: "Installing…", force: true }
                : null;
  // Next to the buttons: what to expect, or the details of what is wrong (those stay even while
  // a note or the fallback says the rest).
  const hint = busy
    ? "Confirm in the Windows prompt. It takes a few seconds."
    : restart
      ? note || fallback
        ? null
        : "Windows needs a restart to finish."
      : update
        ? `Version ${status?.installed_version} is installed; this app brings ${status?.bundled_version}.`
        : driver?.state === "incompatible"
          ? `It speaks protocol ${driver.version}; this version of the app needs ${driver.expected}.`
          : driver?.state === "failed"
            ? `Windows lists it, but it does not answer: ${driver.error}`
            : status?.problem
              ? `Windows reports: ${status.problem}`
              : state === "not_installed" && packaged && !note && !fallback
                ? "Windows asks for permission. Once installed, keys go through it."
                : null;

  return (
    <div
      className={cn(
        "mt-1.5 rounded-lg border pb-3",
        chosen && ready ? "border-accent-line bg-accent-soft" : "border-line bg-app",
      )}
    >
      <ModeRow
        mode={mode}
        value="driver"
        // Chosen (by hand, or before the driver went away) it stays visibly chosen, with the
        // fallback said below; otherwise it can be picked only once the driver is ready.
        disabled={(!ready && !chosen) || busy !== null}
        onSelect={onSelect}
        title={
          <span className="inline-flex flex-wrap items-center gap-2">
            Through the MIDI 2 Keyboard driver
            {badge}
          </span>
        }
      >
        Keyboard keys and mouse input arrive from a HID keyboard and mouse that Windows lists as devices, like ones
        that are plugged in. Media keys Windows passes on itself, as it does for any keyboard's media keys.
      </ModeRow>

      <ul className="mt-1 ml-[34px] flex flex-col gap-1 pr-3 text-sm leading-snug text-fg-muted">
        <Point>Reaches programs that run as administrator, without running this app as administrator.</Point>
        <Point>Sends the keys the other ways cannot: brightness, fast forward and rewind, eject, power, wake up.</Point>
        <Point>Windows repeats held keys itself, at the speed set in its keyboard settings.</Point>
        <Point plain>Numpad keys follow NumLock, like a real keypad.</Point>
        <Point plain>Typing text and moving the pointer to a place on the screen still go the usual way.</Point>
        <Point plain>
          Once installed, any program you run can send input through it, as through a real keyboard and mouse. Removing
          the driver takes that away.
        </Point>
      </ul>

      {status !== null && state !== "unsupported" && (packaged || installed) && (
        <div className="mt-3 ml-[34px] flex flex-wrap items-center gap-x-3 gap-y-2 pr-3">
          {busy === "installing" ? (
            <Button variant="primary" disabled icon={<Loader2 size={14} className="animate-spin" />}>
              {install?.busyLabel ?? "Installing…"}
            </Button>
          ) : (
            install && (
              <Button
                variant="primary"
                disabled={busy !== null}
                icon={<ShieldCheck size={14} />}
                onClick={() => void installDriver(install.force)}
              >
                {install.label}
              </Button>
            )
          )}
          {busy === "removing" ? (
            <span className="inline-flex items-center gap-1.5 text-sm text-fg-muted">
              <Loader2 size={13} className="animate-spin" /> Removing…
            </span>
          ) : (
            installed &&
            busy === null && (
              <Button variant="ghost" size="sm" onClick={() => setConfirmRemove(true)}>
                Remove driver…
              </Button>
            )
          )}
          {hint && <span className="selectable text-sm leading-snug text-fg-faint">{hint}</span>}
        </div>
      )}
      {((!packaged && !installed) || state === "unsupported") && !fallback && (
        <div className="mt-3 ml-[34px] pr-3 text-sm leading-snug text-fg-faint">
          {!packaged ? "This build of MIDI 2 Keyboard does not include the driver." : "Not available on this system."}
        </div>
      )}

      {note && (
        <div
          role="status"
          className={cn(
            "mx-3 mt-3 flex gap-2 rounded-md px-2.5 py-1.5 text-sm leading-snug",
            note.kind === "warning"
              ? "bg-warn-soft text-warn"
              : note.kind === "success"
                ? "bg-midi-soft text-midi"
                : "bg-hover text-fg-muted",
          )}
        >
          {note.kind === "warning" ? (
            <AlertTriangle size={14} className="mt-[1px] shrink-0" />
          ) : note.kind === "success" ? (
            <Check size={14} className="mt-[1px] shrink-0" />
          ) : null}
          <span className="selectable">{note.text}</span>
        </div>
      )}
      {fallback && (
        <div
          className={cn(
            "mx-3 mt-3 flex gap-2 rounded-md px-2.5 py-1.5 text-sm leading-snug",
            ready ? "bg-hover text-fg-muted" : "bg-warn-soft text-warn",
          )}
        >
          {ready ? (
            <Loader2 size={14} className="mt-[1px] shrink-0 animate-spin" />
          ) : (
            <AlertTriangle size={14} className="mt-[1px] shrink-0" />
          )}
          <span>{fallback}</span>
        </div>
      )}

      <ConfirmDialog
        open={confirmRemove}
        onOpenChange={setConfirmRemove}
        title="Remove the driver?"
        description="Windows stops listing the MIDI 2 Keyboard keyboard and mouse, and keys are sent the Automatic way again. Windows asks for permission."
        confirmLabel="Remove"
        onConfirm={() => void removeDriver()}
      />
    </div>
  );
}

function Point({ plain, children }: { plain?: boolean; children: ReactNode }) {
  return (
    <li className="flex gap-2">
      {plain ? (
        <span className="w-[13px] shrink-0 text-center text-fg-faint">·</span>
      ) : (
        <Check size={13} className="mt-[2px] shrink-0 text-midi" />
      )}
      <span>{children}</span>
    </li>
  );
}
