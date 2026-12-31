# Builds the Microsoft Store package. It is not signed: Microsoft signs it when
# it is published in the Store. Partner Center shows the identity values under
# "Product identity"; without them the package is only good for testing.
param(
  [Parameter(Mandatory)] [string] $Version,
  # Folder with sqlvanta.exe and sqlvanta-cli.exe.
  [Parameter(Mandatory)] [string] $Bin,
  # The .msix file to write.
  [Parameter(Mandatory)] [string] $Out,
  # New folder for the unpacked package.
  [Parameter(Mandatory)] [string] $Layout,
  [string] $Identity,
  [string] $Publisher,
  [string] $PublisherName
)
$ErrorActionPreference = "Stop"
if (Test-Path $Layout) { throw "$Layout exists already" }
$given = @($Identity, $Publisher, $PublisherName | Where-Object { $_ }).Count
if ($given -notin 0, 3) { throw "Give all of Identity, Publisher and PublisherName, or none" }
$name = "SQLvanta"
if (-not $given) {
  $name = "SQLvanta (test)"
  $Identity, $Publisher, $PublisherName = "SenthilNasa.SQLvanta.Test", "CN=SQLvanta Test", "Senthil Nasa"
}
if ($Version -notmatch '^(\d+\.\d+\.\d+)') { throw "Not a version: $Version" }
# The Store keeps the fourth number for itself.
$number = "$($Matches[1]).0"

$root = (Resolve-Path "$PSScriptRoot\..\..\..").Path
New-Item -ItemType Directory "$Layout\Assets" | Out-Null
$Layout = (Resolve-Path $Layout).Path
Copy-Item "$Bin\sqlvanta.exe", "$Bin\sqlvanta-cli.exe" $Layout
Copy-Item "$root\LICENSE" "$Layout\LICENSE.txt"

$text = [IO.File]::ReadAllText("$PSScriptRoot\AppxManifest.xml")
$values = @{ IDENTITY = $Identity; PUBLISHER = $Publisher; PUBLISHERNAME = $PublisherName; DISPLAYNAME = $name; VERSION = $number }
foreach ($key in $values.Keys) {
  $text = $text.Replace("@$key@", [Security.SecurityElement]::Escape($values[$key]))
}
[IO.File]::WriteAllText("$Layout\AppxManifest.xml", $text)

Add-Type -AssemblyName System.Drawing
# Drawings for light and dark mode, and simpler ones for up to 32 pixels.
$art = @{}
foreach ($kind in "icon", "icon-small", "icon-dark", "icon-dark-small") {
  $art[$kind] = [Drawing.Image]::FromFile("$root\packaging\$kind.png")
}
$sizes = [ordered]@{ "StoreLogo" = 50; "Square44x44Logo" = 44; "Square150x150Logo" = 150 }
foreach ($n in 16, 24, 32, 48, 256) {
  $sizes["Square44x44Logo.targetsize-$n"] = $n
  # Windows takes the first one in dark mode, the second in light mode.
  $sizes["Square44x44Logo.targetsize-${n}_altform-unplated"] = $n
  $sizes["Square44x44Logo.targetsize-${n}_altform-lightunplated"] = $n
}
foreach ($file in $sizes.Keys) {
  $n = $sizes[$file]
  $image = New-Object Drawing.Bitmap $n, $n
  $canvas = [Drawing.Graphics]::FromImage($image)
  $canvas.InterpolationMode = "HighQualityBicubic"
  $canvas.PixelOffsetMode = "HighQuality"
  $kind = if ($file.EndsWith("altform-unplated")) { "icon-dark" } else { "icon" }
  if ($n -le 32) { $kind += "-small" }
  $canvas.DrawImage($art[$kind], 0, 0, $n, $n)
  $canvas.Dispose()
  $image.Save("$Layout\Assets\$file.png", [Drawing.Imaging.ImageFormat]::Png)
  $image.Dispose()
}
$art.Values | ForEach-Object { $_.Dispose() }

$kit = "${env:ProgramFiles(x86)}\Windows Kits\10\bin"
$tools = Get-ChildItem "$kit\10.*\x64\makeappx.exe" | Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $tools) { throw "makeappx.exe is missing: install the Windows SDK" }
$dir = $tools.DirectoryName
# The index that lets Windows find the icon sizes.
& "$dir\makepri.exe" createconfig /cf "$Layout\priconfig.xml" /dq en-US /o | Out-Null
if ($LASTEXITCODE) { throw "makepri createconfig failed" }
& "$dir\makepri.exe" new /pr $Layout /cf "$Layout\priconfig.xml" /of "$Layout\resources.pri" /o | Out-Null
if ($LASTEXITCODE) { throw "makepri new failed" }
Remove-Item "$Layout\priconfig.xml"
$log = & "$dir\makeappx.exe" pack /o /d $Layout /p $Out
if ($LASTEXITCODE) { throw "makeappx failed: $($log | Select-Object -Last 5)" }
"$Identity $number"
