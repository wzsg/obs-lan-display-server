param(
    [string]$WhipUrl = "http://127.0.0.1:8080/whip",
    [int]$Fps = 60
)

Write-Host "Pushing 1280x720@${Fps}fps zero-latency H.264 WHIP test stream to $WhipUrl ..." -ForegroundColor Cyan
Write-Host "(Press Ctrl+C to stop test stream and switch to OBS)" -ForegroundColor Yellow

ffmpeg -re `
  -f lavfi -i "testsrc2=size=1280x720:rate=$Fps" `
  -c:v libx264 -preset ultrafast -tune zerolatency `
  -profile:v baseline -pix_fmt yuv420p `
  -g $Fps -bf 0 -b:v 4000k `
  -f whip $WhipUrl
