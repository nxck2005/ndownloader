; Windows installer, built by the release workflow with Inno Setup.
; Installs for the current user only, so it never asks for an administrator.

#ifndef AppVersion
  #error Pass the version with /DAppVersion=x.y.z
#endif
#define Artifact "ndownloader-windows-x86_64"

[Setup]
; Keep this ID, or updates install as a second app.
AppId={{53558932-5FAA-495A-BFCC-C24F648C705A}
AppName=ndownloader
AppVersion={#AppVersion}
AppPublisher=nxck2005
AppPublisherURL=https://github.com/nxck2005/ndownloader
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={autopf}\ndownloader
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
SetupIconFile=ndownloader.ico
UninstallDisplayIcon={app}\ndownloader.ico
WizardStyle=modern
OutputDir=..\..\dist
OutputBaseFilename={#Artifact}-setup

[Tasks]
Name: desktopicon; Description: "Add a desktop shortcut"

[Files]
Source: "..\..\dist\{#Artifact}\*"; DestDir: "{app}"; Flags: ignoreversion
Source: "ndownloader.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\ndownloader"; Filename: "{app}\ndownloader-gui.exe"; IconFilename: "{app}\ndownloader.ico"
Name: "{autodesktop}\ndownloader"; Filename: "{app}\ndownloader-gui.exe"; IconFilename: "{app}\ndownloader.ico"; Tasks: desktopicon; Check: not IsUpdate

[Run]
; Points the browsers at the installed copy, also when it replaces an unpacked one.
Filename: "{app}\ndownloader-host.exe"; Parameters: "--install-manifests"; Flags: runhidden
Filename: "{app}\ndownloader-gui.exe"; Description: "Open ndownloader"; Flags: nowait postinstall skipifsilent
Filename: "{app}\ndownloader-gui.exe"; Flags: nowait; Check: ReopensApp

[Registry]
; Written by ndownloader-host above. Listed so that uninstalling removes them.
Root: HKCU; Subkey: "Software\Mozilla\NativeMessagingHosts\com.ndownloader.host"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Google\Chrome\NativeMessagingHosts\com.ndownloader.host"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Chromium\NativeMessagingHosts\com.ndownloader.host"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.ndownloader.host"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Microsoft\Edge\NativeMessagingHosts\com.ndownloader.host"; Flags: dontcreatekey uninsdeletekey

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\ndownloader\manifests"
Type: filesandordirs; Name: "{userappdata}\ndownloader\updates"

[Code]
{ The app updates itself with /update=quit or /update=restart. }
function IsUpdate: Boolean;
begin
  { Keeps a desktop shortcut deleted if the user deleted it. }
  Result := ExpandConstant('{param:update}') <> '';
end;

function ReopensApp: Boolean;
begin
  Result := ExpandConstant('{param:update}') = 'restart';
end;
