// Render the first page with the pinned Poppler CLI defaults.
#include <cmath>
#include <cstdio>
#include <memory>
#include <utility>

#include <GlobalParams.h>
#include <PDFDoc.h>
#include <SplashOutputDev.h>
#include <splash/SplashBitmap.h>
#include <splash/SplashErrorCodes.h>

int main(int argc, char **argv)
{
    if (argc != 2)
        return 2;
    globalParams = std::make_unique<GlobalParams>();
    PDFDoc document(std::make_unique<GooString>(argv[1]));
    if (!document.isOk() || document.getNumPages() < 1)
        return 1;

    constexpr int page = 1;
    constexpr double dpi = 96;
    double width = std::ceil(document.getPageMediaWidth(page) * dpi / 72);
    double height = std::ceil(document.getPageMediaHeight(page) * dpi / 72);
    int rotation = document.getPageRotate(page);
    if (rotation == 90 || rotation == 270)
        std::swap(width, height);
    if (!(width > 0 && width <= 4096 && height > 0 && height <= 4096 && width * height <= 3000000))
        return 1;

    SplashColor white = { 255, 255, 255 };
    SplashOutputDev output(splashModeRGB8, 4, false, white);
    output.setFontAntialias(true);
    output.setVectorAntialias(true);
    output.setEnableFreeType(true);
    output.startDoc(&document);
    document.displayPageSlice(&output, page, dpi, dpi, 0, true, false, false,
                              0, 0, static_cast<int>(width), static_cast<int>(height));
    auto *bitmap = output.getBitmap();
    if (!bitmap || bitmap->getWidth() != width || bitmap->getHeight() != height)
        return 1;
    if (std::fputs("1\n", stdout) == EOF || bitmap->writePNMFile(stdout) != splashOk || std::fflush(stdout) != 0)
        return 1;
    return 0;
}
