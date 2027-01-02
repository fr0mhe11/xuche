# `xuche` 설치 및 데스크톱 환경(DE)별 셋업 총정리

## 1. 데스크톱 환경(DE) / 세션별 총정리 표

| 환경 / 세션 | 사용하는 프론트엔드 | 환경 변수 설정 | 활성화 / 시작 방법 | 주의사항 |
|---|---|---|---|---|
| **GNOME Wayland** *(기본)* | `xuche-ibus-engine` (`ibus-daemon` 연동) | **기본 미설정** (`GTK_IM_MODULE`, `QT_IM_MODULE`, `XMODIFIERS` 비워둠)<br>*(선택 우회: `=ibus` 가능하나 기본 권장 아님)* | 1. 패키지 설치 시 `/usr/share/ibus/component/xuche.xml` 자동 등록<br>2. `ibus restart` (또는 재로그인)<br>3. **설정 → 키보드 → 입력 소스 → `+` → 한국어 → `Xuche (Korean)`** 추가<br>4. `xuche start` (데몬 + 트레이 기동) | `GTK_IM_MODULE=xuche`, `QT_IM_MODULE=xuche`를 전역 설정하면 GNOME 내장 `ibus-daemon`과 포커스 충돌(split-brain) 발생. `=ibus` 직접 경로는 작동은 하지만 기본 권장 설정은 아님(아래 4절 참고). |
| **KDE Plasma Wayland** *(기본)* | `xuche-wayland` (KWin v1) + `xuche-xim` (XWayland) + `xuche-ibus` (Flatpak) | `XMODIFIERS=@im=xuche`<br>*(선택: `QT_IM_MODULES="wayland;xuche;ibus"`)*<br>`GTK_IM_MODULE`/`QT_IM_MODULE`는 비워둠 | 1. **시스템 설정 → 키보드 → 가상 키보드**에서 **`xuche (Wayland)`** 선택 (`/usr/share/applications/xuche-kde.desktop`)<br>2. `xuche start --frontend xim,ibus` | KWin이 `xuche-wayland`를 직접 실행해야 창별 한/영 전환(`org_kde_plasma_window_management`)이 동작함. |
| **wlroots Wayland** *(Hyprland, Sway, Niri, River)* | `xuche-wayland` (v2) + `xuche-xim` + `xuche-ibus` | `XMODIFIERS=@im=xuche`<br>`GTK_IM_MODULE`/`QT_IM_MODULE`는 비워둠 | 컴포지터 시작 스크립트(`exec-once` 등)에 추가:<br>`xuche start --frontend wayland,xim,ibus` | Wayland 네이티브 앱은 `text-input-v3`로, XWayland는 XIM으로, Flatpak은 `xuche-ibus`로 자동 라우팅됨. |
| **Wayland 직접 `.so` 모드** *(파워유저 선택)* | GTK3/GTK4/Qt6 `.so` + `xuche-xim` | `XMODIFIERS=@im=xuche`<br>`GTK_IM_MODULE=xuche`<br>`QT_IM_MODULE=xuche`<br>`QT_IM_MODULES=xuche` | `xuche start --frontend xim,ibus` | `libxuche_client.so.0` → `input.sock` 직접 연결. GNOME Wayland에서는 비권장. |
| **X11 세션** *(i3, XFCE, GNOME/KDE X11 등)* | GTK3/GTK4/Qt6 `.so` + `xuche-xim` *(선택: `xuche-ibus`)* | `XMODIFIERS=@im=xuche`<br>`GTK_IM_MODULE=xuche`<br>`QT_IM_MODULE=xuche`<br>`QT_IM_MODULES=xuche` | `~/.xprofile` 또는 `~/.xinitrc`에 환경변수 + `xuche start --frontend xim,ibus` | X11에는 Wayland `text-input`이 없으므로 4개 환경변수 모두 설정. |
| **Flatpak 앱** *(비-GNOME DE)* | `xuche-ibus` (`org.freedesktop.portal.IBus`) | 앱별 추가 환경변수 불필요 | `xuche start --frontend ...,ibus` | 샌드박스 앱은 호스트 `.so`를 로드하지 못하므로 `xuche-ibus` 포털 브리지가 처리함. *(GNOME에서는 기본 `ibus-daemon`이 자동 처리)* |

---

## 2. 패키지 구성 및 설치

| 패키지 | 포함 내용 | 비고 |
|---|---|---|
| `xuche` | `xuche`, `xuche-daemon`, `xuche-wayland`, `xuche-xim`, `xuche-ibus`, `xuche-ibus-engine`, `xuche-output-cli`, `xuche-tray`, `libxuche_client.so.0`, `xuche.xml`, `xuche-kde.desktop` | 필수 코어 (`systemd` 의존성 없음) |
| `xuche-gtk3` | `im-xuche.so` | GTK3 직접 IM 모듈 (설치 시 `gtk-query-immodules-3.0` 자동 갱신) |
| `xuche-gtk4` | `libim-xuche.so` | GTK4 GIO IM 모듈 (설치 시 `gio-querymodules` 자동 갱신) |
| `xuche-qt6` | `libxucheplatforminputcontextplugin.so` | Qt6 입력 컨텍스트 플러그인 |
| `xuche-settings` | `xuche-settings` GUI + `xuche-settings.desktop` + 앱 아이콘 | GTK4 + Libadwaita 설정 앱 |
| `xuche-devel` / `xuche-dev` | `libxuche_client.so` 심볼릭 링크 + `xuche_client.h` | 개발용 헤더 |

### 설치 명령어
- **openSUSE (RPM):**
  ```bash
  sudo zypper in --allow-unsigned-rpm dist/rpm/xuche-*.rpm
  ```
- **Fedora (RPM):**
  ```bash
  sudo dnf install dist/rpm/xuche-*.rpm
  ```
- **Debian / Ubuntu (DEB):**
  ```bash
  sudo apt install ./dist/deb/xuche*.deb
  ```
  > **참고:** 배포용 `.deb`는 타깃 Debian/Ubuntu의 `glibc`/Qt6/GTK ABI 일치를 위해 Debian/Ubuntu 환경에서 `./packaging/scripts/build-deb.sh` (`dpkg-buildpackage`)로 빌드하는 것을 권장합니다.

---

## 3. GNOME Wayland 상세 셋업 (IBus 내장 환경)

GNOME은 자체 `ibus-daemon`을 항상 실행하므로, `xuche`를 **IBus 엔진(`xuche-ibus-engine`)** 으로 등록해 사용합니다.

1. **패키지 설치**
   - `xuche` 설치 시 `/usr/share/ibus/component/xuche.xml`이 설치되고 `ibus write-cache --system`이 자동 실행됩니다.
2. **IBus 컴포넌트 반영**
   ```bash
   ibus restart
   ```
   *(GNOME 설정에 바로 보이지 않으면 로그아웃 후 재로그인)*
3. **GNOME 입력 소스 등록**
   - **설정(Settings) → 키보드(Keyboard) → 입력 소스(Input Sources) → `+` → 한국어(Korean) → `Xuche (Korean)`** 선택
   - 기존 `ibus-hangul`과 함께 두면 전환 시 혼동되므로, `Xuche (Korean)` 하나만 두거나 기본 입력 소스로 올리는 것을 권장합니다.
   - *(CLI로 즉시 전환 테스트 시: `ibus engine xuche` 또는 `xuche start --activate-ibus`)*
4. **`xuche-daemon` 실행 및 로그인 자동 시작**
   - 수동 실행:
     ```bash
     xuche start
     ```
     *(GNOME에서는 `ibus-daemon`이 `xuche-ibus-engine`을 자동 실행하므로 `--frontend` 옵션 없이 `xuche start`만 실행하면 데몬 + 트레이가 뜹니다.)*
   - 로그인 시 자동 시작 (init 시스템 무관 XDG Autostart):
     `~/.config/autostart/xuche.desktop` 생성:
     ```ini
     [Desktop Entry]
     Type=Application
     Name=Xuche Daemon
     Exec=/usr/bin/xuche start
     X-GNOME-Autostart-enabled=true
     ```
5. **상태 점검**
   ```bash
   xuche check
   xuche status
   ```
   - `IBus component XML`: `[OK] /usr/share/ibus/component/xuche.xml`
   - `IBus active engine`: `[OK] xuche`
   - `GTK_IM_MODULE` / `QT_IM_MODULE`: 경고 없음(미설정 상태)이면 정상.

---

## 4. 자주 발생하는 문제 점검

- **GNOME에서 `Xuche (Korean)`을 선택했는데 영어만 입력됨:** `xuche-daemon`이 실행 중인지 `xuche status`로 확인하고, 꺼져 있으면 `xuche start` 실행.
- **GNOME 설정 목록에 `Xuche (Korean)`이 안 보임:** `sudo ibus write-cache --system && ibus restart` 실행 후 설정 창을 다시 열거나 재로그인.
- **GNOME에서 한글 조합 중 포커스/중복 입력 꼬임:** `~/.profile`, `/etc/environment`, `~/.config/environment.d/` 등에 `GTK_IM_MODULE=xuche` 또는 `QT_IM_MODULE=xuche`가 남아 있는지 확인 후 제거.
- **GNOME Wayland에서 Firefox / Qt6 앱(FeatherPad, Kate, KWrite 등) 포커스 아웃 시 미확정 글자 유실·덮어쓰기:** Wayland `zwp_text_input_v3` `leave` 한계로 발생하는 현상입니다. 필요 시 `GTK_IM_MODULE=ibus`, `QT_IM_MODULE=ibus`, `QT_IM_MODULES=ibus`를 설정하면 GNOME `ibus-daemon`을 직접 경유해 동작 자체는 잘 작동하지만, Wayland 네이티브 `text-input` 경로를 우회하므로 기본 권장 설정은 아닙니다(`xuche check`에서 `[OK - warn]` 표시).
- **설정 앱 열기:** 앱 런처에서 **Xuche Settings** 실행 또는 터미널에서 `xuche settings`.
