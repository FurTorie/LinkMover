; Installeur Windows de LinkMover (Inno Setup 6).
; Construit par .github/workflows/release.yml :  iscc /DAppVersion=X.Y.Z installer\linkmover.iss
; Installation par utilisateur (pas besoin d'être admin), dans %LOCALAPPDATA%\Programs\LinkMover.
; Mise à jour : l'app lance cet installeur avec /VERYSILENT ; il ferme l'app, la remplace puis la relance.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
; Ne jamais changer AppId : c'est lui qui fait qu'une nouvelle version remplace l'ancienne.
AppId={{6F1C2D7A-4B8E-4C1F-9A3D-2E5B7C9D0A41}
AppName=LinkMover
AppVersion={#AppVersion}
AppVerName=LinkMover {#AppVersion}
AppPublisher=FurTorie
AppPublisherURL=https://github.com/FurTorie/LinkMover
AppUpdatesURL=https://github.com/FurTorie/LinkMover/releases
DefaultDirName={autopf}\LinkMover
DefaultGroupName=LinkMover
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=LinkMover-Setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=LinkMover
UninstallDisplayIcon={app}\LinkMover.exe
SetupIconFile=..\assets\linkmover.ico
CloseApplications=force
RestartApplications=no
VersionInfoVersion={#AppVersion}

[Languages]
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\linkmover.exe"; DestDir: "{app}"; DestName: "LinkMover.exe"; Flags: ignoreversion

[Icons]
Name: "{group}\LinkMover"; Filename: "{app}\LinkMover.exe"
Name: "{group}\Désinstaller LinkMover"; Filename: "{uninstallexe}"
Name: "{autodesktop}\LinkMover"; Filename: "{app}\LinkMover.exe"; Tasks: desktopicon

[Run]
; Installation normale : case « Lancer LinkMover » à la fin.
Filename: "{app}\LinkMover.exe"; Description: "{cm:LaunchProgram,LinkMover}"; Flags: nowait postinstall skipifsilent
; Mise à jour lancée par l'app (silencieuse) : on relance l'app tout de suite.
Filename: "{app}\LinkMover.exe"; Flags: nowait; Check: WizardSilent
