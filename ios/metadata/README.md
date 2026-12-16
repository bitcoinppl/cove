# App Store metadata

Text and art for Cove's App Store listing. Nothing here is built into the app.

```
en-US/
  description.txt                 product page description
  product-page-header.png         header above the icon on the product page, 3840x1646
  screenshots/iphone-6.9/         Dynamic Island large display, 1320x2868, in upload order
  screenshots/iphone-6.3/         Dynamic Island medium display, 1206x2622, in upload order
art/
  header/                         source for the product page header
  screenshots/                    source for the screenshots
    captures/                     simulator captures the panels frame
```

## Placements

- **Screenshots** are required. With no search results asset uploaded, App Store search shows the
  first three side by side, so screenshots 1 to 3 each lead with one benefit: self-custody,
  hardware wallets and Cloud Backup. App Store Connect requires the medium display set and fills
  smaller sizes from it, so upload both sets
- **Product page header** only appears on Cove's own page, so it carries the brand lockup rather
  than a pitch
- **Search results asset** (3:2, up to 3840x2560) replaces the screenshots in search, so leave it
  empty. When the header is uploaded as a universal 5244x2950 asset, leave "Use header asset in
  search results" unticked

## Rendering

Both scripts need Google Chrome and ImageMagick, and write straight into `en-US/`.

```sh
ios/metadata/art/screenshots/render.sh
ios/metadata/art/header/render.sh          # GUIDES=1 overlays Apple's safe area
```

Change the headlines and subheads in the `PANELS` table in `art/screenshots/panel.html`.

## Recapturing the screens

The captures are 1206x2622 iPhone 17 simulator screenshots in dark mode, with the status bar set to
9:41:

```sh
xcrun simctl status_bar <udid> override --time "9:41" --dataNetwork wifi --wifiMode active \
  --wifiBars 3 --cellularMode active --cellularBars 4 --batteryState discharging --batteryLevel 100
```

- `home.png` and `hw-qr.png`: the app pointed at `cove-fake-node` on a mainnet chain
  (`POST /reset` with `{"network":"bitcoin"}`), with wallets funded through `/fund-wallet` and the
  hardware wallet imported through the `COVE_UI_TEST_QR_SCRIPT` seam
- `cloud-verified.png`: the `CoveCloudBackupUITestHost` app with a `freshEnable` script in its
  `COVE_CLOUD_BACKUP_UI_CONTROL_DIR`, so Cloud Backup runs against scripted iCloud and passkey
  providers

Give the wallets realistic names, labels and history before capturing, and keep the fingerprints
consistent across panels so the set reads as one person's wallets.
