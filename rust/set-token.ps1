# Stores your Discord token in Windows Credential Manager for dcmod-native.
# Prompts with hidden input; the token never touches disk or shell history.
$sec = Read-Host -AsSecureString "Discord token"
$tok = [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($sec))
cmdkey /generic:"token.dcmod" /user:"token" /pass:"$tok" | Out-Null
Write-Host "Saved."
