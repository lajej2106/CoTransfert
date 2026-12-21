@echo off
rem ============================================================================
rem  Compile CoTransfert et cree cotransfert.jar a la racine du projet (Windows).
rem  Equivalent Linux / macOS : compiler.sh.
rem  Il faut un JDK 21 ou plus recent (javac et jar), pas seulement un Java :
rem  cherche dans COTRANSFERT_JDK, JAVA_HOME, le PATH, puis les emplacements usuels.
rem  Le jar en place n'est remplace que si toute la compilation a reussi.
rem
rem  compiler.cmd --sans-pause   n'attend pas de touche a la fin.
rem ============================================================================
setlocal EnableExtensions DisableDelayedExpansion
cd /d "%~dp0.."
set "ATTENTE=1"
if /i "%~1"=="--sans-pause" set "ATTENTE="

set "JDK="
if defined COTRANSFERT_JDK call :essai "%COTRANSFERT_JDK%\bin"
if defined JAVA_HOME call :essai "%JAVA_HOME%\bin"
for /f "delims=" %%p in ('where javac.exe 2^>nul') do call :essai "%%~dpp."
call :dossier "%USERPROFILE%\.jdks"
call :dossier "%ProgramFiles%\Java"
call :dossier "%ProgramFiles%\Eclipse Adoptium"
call :dossier "%ProgramFiles%\Microsoft"
call :dossier "%ProgramFiles%\Zulu"
call :dossier "%ProgramFiles%\Amazon Corretto"
call :dossier "%ProgramFiles%\BellSoft"
call :dossier "%ProgramFiles%\RedHat"
call :dossier "%ProgramFiles%\OpenJDK"
call :dossier "%ProgramFiles%\SapMachine"
call :dossier "%LOCALAPPDATA%\Programs\Eclipse Adoptium"
call :dossier "%LOCALAPPDATA%\Programs\Microsoft"
call :dossier "%USERPROFILE%\scoop\apps"
call :dossier "%USERPROFILE%\.sdkman\candidates\java"
if not defined JDK (
    echo [ERREUR] Aucun JDK 21 ou plus recent ^(javac et jar^) n'a ete trouve.
    echo Indiquer son dossier puis relancer :
    echo     set COTRANSFERT_JDK=C:\chemin\du\jdk
    goto echec
)

echo Compilation avec "%JDK%"
if exist build\classes rmdir /s /q build\classes
if not exist build\classes mkdir build\classes
if errorlevel 1 goto echec
"%JDK%\javac.exe" --release 21 -encoding UTF-8 -Xlint:all -d build\classes src\main\java\cotransfert\*.java
if errorlevel 1 goto echec
xcopy src\main\resources build\classes /e /i /y /q >nul
if errorlevel 1 goto echec
"%JDK%\jar.exe" --create --file build\cotransfert.jar --main-class cotransfert.Agent -C build\classes .
if errorlevel 1 goto echec

move /y build\cotransfert.jar cotransfert.jar >nul
if errorlevel 1 (
    echo [ERREUR] cotransfert.jar n'a pas pu etre remplace : CoTransfert tourne sans doute.
    echo Le quitter depuis sa page, puis relancer ce script.
    echo Le nouveau jar est dans "%CD%\build\cotransfert.jar".
    goto echec
)
echo OK : "%CD%\cotransfert.jar"
if defined ATTENTE pause
exit /b 0

:echec
echo.
echo La compilation a echoue : cotransfert.jar n'a pas ete remplace.
if defined ATTENTE pause
exit /b 1

rem --- Essaie chaque sous-dossier d'un emplacement d'installation.
:dossier
if defined JDK exit /b 0
if not exist "%~1\" exit /b 0
for /d %%d in ("%~1\*") do (
    call :essai "%%~d\bin"
    call :essai "%%~d\current\bin"
)
exit /b 0

rem --- Retient ce dossier bin s'il contient javac et jar en version 21 ou plus.
:essai
if defined JDK exit /b 0
if not exist "%~1\javac.exe" exit /b 0
if not exist "%~1\jar.exe" exit /b 0
set "MAJ="
for /f "tokens=2 delims=.-+ " %%v in ('^""%~1\javac.exe" -version 2^>^&1 ^| findstr /b /c:"javac "^"') do if not defined MAJ set "MAJ=%%v"
if not defined MAJ exit /b 0
if %MAJ% GEQ 21 set "JDK=%~1"
exit /b 0
